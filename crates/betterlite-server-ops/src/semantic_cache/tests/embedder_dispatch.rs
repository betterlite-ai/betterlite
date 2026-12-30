use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_error::{parse::extract_facts, status::status_error_class};
use betterlite_models::decisions::Json as ModelValue;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::types::AsyncAnswer;
use betterlite_sdk::router_single_calls::CallResult;
use rstest::rstest;
use tokio::sync::OnceCell;

use super::super::reply::Reply;
use super::super::routed::RoutedEmbeddings;
use super::{DEFAULT_MODEL, Models, SemanticDeps, deps, install, redis_and_qdrant};

#[derive(Default)]
pub(super) struct Gateway(Mutex<Vec<RequestMap>>);

pub(super) fn rate_limit() -> GenericError {
    let facts = extract_facts(&[], Some(429));
    let class = status_error_class(&facts, "embedding rate limited", "", None, None).unwrap();
    GenericError::from(class)
}

#[async_trait]
impl GenericCallExecutor for Gateway {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        assert_eq!(request.call_type, "aembedding");
        let ModelValue::Text(prompt) = &request.args["input"] else {
            panic!("expected cache prompt")
        };
        let ModelValue::Text(model) = &request.args["model"] else {
            panic!("expected embedding model")
        };
        let reply = match prompt.as_str() {
            "rate limit" => return Err(rate_limit()),
            "unexpected reply" => return Ok(GenericOutcome::Bytes(Vec::new())),
            "empty reply" => r#"{"data":[]}"#,
            "empty vector" => r#"{"data":[{"embedding":[]},{"embedding":[5]}]}"#,
            "wide vector" => r#"{"data":[{"embedding":[0.5,1.0e40]}]}"#,
            "float32 bounds" => {
                r#"{"data":[{"embedding":[-3.4028234663852886e38,3.4028234663852886e38]}]}"#
            }
            "hello there" => r#"{"data":[{"embedding":[1]},{"embedding":[9]}]}"#,
            "hello there world" => r#"{"data":[{"embedding":[2]}]}"#,
            "hello" if model == "actual" => r#"{"data":[{"embedding":[3]}]}"#,
            "hello" if model == "openai/llama-3" => r#"{"data":[{"embedding":[4]}]}"#,
            _ => r#"{"data":[{"embedding":[0]}]}"#,
        };
        self.0.lock().unwrap().push(request.args);
        Ok(GenericOutcome::Json(serde_json::from_str(reply).unwrap()))
    }
}

pub(super) struct Available {
    executor: Arc<dyn GenericCallExecutor>,
    seen: Mutex<Vec<(String, ModelValue, RequestMap)>>,
}

#[async_trait]
impl RoutedEmbeddings for Available {
    async fn embed(&self, model: &str, input: ModelValue, mut fields: RequestMap) -> CallResult {
        self.seen
            .lock()
            .unwrap()
            .push((model.to_owned(), input.clone(), fields.clone()));
        fields.insert("input".to_owned(), input);
        fields.insert("model".to_owned(), ModelValue::Text("actual".to_owned()));
        let request = GenericRequest {
            call_type: "aembedding".to_owned(),
            args: fields,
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
        executor: Arc::clone(inputs.embedding.get().unwrap()),
        seen: Mutex::default(),
    });
    let routing: Arc<dyn RoutedEmbeddings> = Arc::<Available>::clone(&available);
    inputs
        .routing
        .set(Arc::downgrade(&routing))
        .unwrap_or_else(|_error| panic!("router was already initialized"));
    available
}

fn check_direct(gateway: &Gateway) {
    let expected: RequestMap = serde_json::from_str(
        r#"{"model":"text-embedding-ada-002","input":"hello there world","timeout":2.5}"#,
    )
    .unwrap();
    assert_eq!(*gateway.0.lock().unwrap(), [expected.clone(), expected]);
}

#[tokio::test]
async fn embedder_keeps_empty_first_vector() {
    let inputs = deps(&[]);
    let (redis, qdrant) = redis_and_qdrant(&inputs);
    let prompt = "empty vector";
    let stored = redis.embedder.embed(prompt, None).await.unwrap();
    let original = qdrant.embedder.embed(prompt, None).await.unwrap();
    assert!(stored.is_empty());
    assert!(original.is_empty());
}

#[tokio::test]
async fn embedder_keeps_gateway_failure() {
    let (_, qdrant) = redis_and_qdrant(&deps(&[]));
    let rate_limited = qdrant.embedder.embed("rate limit", None).await.unwrap_err();
    assert_eq!(rate_limited.to_string(), rate_limit().to_string());
    let wrong_reply = qdrant
        .embedder
        .embed("unexpected reply", None)
        .await
        .unwrap_err();
    assert_eq!(
        wrong_reply.to_string(),
        "unexpected gateway embedding reply"
    );
}

#[tokio::test]
async fn embedder_live_router() {
    let mut inputs = deps(&[("SEMANTIC_CACHE_EMBEDDING_TIMEOUT_SECONDS", "2.5")]);
    let gateway = Arc::new(Gateway::default());
    inputs.embedding = Arc::new(OnceCell::new_with(Some(Arc::<Gateway>::clone(&gateway))));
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
    check_direct(&gateway);
    install(&models);
    let redis_vector = redis.embedder.embed(prompt, caller).await.unwrap();
    let qdrant_vector = qdrant.embedder.embed(prompt, caller).await.unwrap();
    assert_eq!(redis_vector, [1.0_f32]);
    assert_eq!(qdrant_vector, [1.0_f64]);
    check_router(&router, &metadata);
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

#[rstest]
#[case::score(r#"{"data":[{"embedding":0}]}"#, "invalid embedding number")]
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
