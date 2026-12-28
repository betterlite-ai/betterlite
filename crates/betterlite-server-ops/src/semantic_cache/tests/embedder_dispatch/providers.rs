#![cfg(test)]

use std::sync::Arc;
use std::{ptr, thread};

use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use betterlite_config::loader::ConfigLoader;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::catalog::BundledCatalog;
use betterlite_provider::data_cloud_dispatch::error::DispatchError as CloudError;
use betterlite_provider::operation::OperationError;
use betterlite_provider::self_hosted_dispatch::runtime::SelfHostedRuntime;
use betterlite_router::semantic_embeddings::EmbeddingFailure as _;
use betterlite_sdk::call_setup::RequestMap;
use rstest::rstest;

use super::{
    ModelValue, Models, Providers, REDIS, SemanticBackend, SemanticDeps, attach, build, deployment,
    deps, install, serve_routes,
};
use crate::semantic_cache::{dispatch::AdapterRuntimes, embedder::CallError};

fn runtime(base: &str) -> SemanticDeps {
    let inputs = deps(&[
        ("HOSTED_VLLM_API_BASE", base),
        ("HOSTED_VLLM_API_KEY", "embed-test"),
        ("XINFERENCE_API_BASE", base),
        ("XINFERENCE_API_KEY", "embed-test"),
    ]);
    let config = ConfigLoader {
        lookup: inputs.env.clone(),
    }
    .load("{}")
    .unwrap();
    let self_hosted = SelfHostedRuntime::new(
        &config,
        inputs.env.clone(),
        &inputs.client,
        &BundledCatalog::default().get(),
    )
    .unwrap();
    inputs
        .runtimes
        .set(AdapterRuntimes {
            regional: None,
            self_hosted: Some(Arc::new(self_hosted)),
            secrets: None,
        })
        .unwrap_or_else(|_previous| panic!("the provider runtime was already installed"));
    inputs
}

#[tokio::test]
async fn embedder_routes_databricks() {
    let route = post(
        |headers: HeaderMap, Json(body): Json<RequestMap>| async move {
            assert_eq!(headers["authorization"], "Bearer databricks-secret");
            assert_eq!(body["input"].as_str(), Some("hello"));
            assert_eq!(body["model"].as_str(), Some("bge-large"));
            r#"{"object":"list","model":"bge-large","data":[{"object":"embedding","index":0,"embedding":[0.75]}],"usage":{"prompt_tokens":1,"total_tokens":1}}"#
        },
    );
    let (base, _server) = serve_routes(Router::new().route("/embeddings", route)).await;
    let mut inputs = deps(&[]);
    let models = Arc::new(Models::default());
    install(&models, &base);
    models.0.lock().unwrap().as_mut().unwrap().litellm_params =
        deployment("databricks/bge-large", &base, Some("databricks-secret"));
    let _routing = attach(&mut inputs, &models);
    let SemanticBackend::Redis(cache, _) = build(REDIS, &inputs) else {
        panic!("expected Redis");
    };
    assert_eq!(
        cache.embedder.embed("hello", None).await.unwrap(),
        [0.75_f32]
    );
}

#[tokio::test]
async fn embedder_databricks_uses_sdk_credentials_and_keeps_status() {
    let route = post(|headers: HeaderMap| async move {
        assert_eq!(headers["authorization"], "Bearer sdk-secret");
        StatusCode::TOO_MANY_REQUESTS
    });
    let (base, _server) = serve_routes(Router::new().route("/embeddings", route)).await;
    let config = ConfigLoader {
        lookup: Default::default(),
    }
    .load(&format!(
        "litellm_settings: {{api_base: {base}, api_key: sdk-secret}}"
    ))
    .unwrap();
    let mut inputs = deps(&[]);
    inputs.sdk = config.sections.resource_sdk_settings;
    let args =
        serde_json::from_str(r#"{"model":"databricks/bge-large","input":"hello","timeout":1}"#)
            .unwrap();
    let Err(error) = Providers::new(&inputs).embed(args).await else {
        panic!("expected Databricks rate limit");
    };
    assert_eq!(error.status_code(), Some(429_u16));
}

#[test]
fn embedder_preserves_operation_status_across_cloud_transport() {
    let provider_rejection = || OperationError::Provider {
        response: Box::new(UpstreamResponse {
            status: 429,
            headers: HeaderMap::new(),
            body: Vec::new(),
        }),
    };
    let operation = CallError::from(Box::new(provider_rejection()));
    let cloud = CallError::from(Box::new(CloudError::Transport(provider_rejection())));
    assert_eq!(operation.status_code(), Some(429_u16));
    assert_eq!(cloud.status_code(), Some(429_u16));

    let timeout = CallError::from(Box::new(CloudError::Transport(OperationError::Timeout)));
    assert_eq!(timeout.status_code(), None);
}

#[tokio::test]
async fn embedder_infinity_forwards_modality() {
    let route = post(|Json(body): Json<RequestMap>| async move {
        assert_eq!(body["modality"].as_str(), Some("text"));
        r#"{"object":"list","model":"native","data":[{"object":"embedding","index":0,"embedding":[0.75]}]}"#
    });
    let (base, _server) = serve_routes(Router::new().route("/embeddings", route)).await;
    let inputs = deps(&[]);
    let args = serde_json::from_str(&format!(r#"{{"model":"infinity/native","input":"hello","api_base":"{base}","timeout":1,"modality":"text"}}"#)).unwrap();
    let found = Providers::new(&inputs).embed(args).await.unwrap();
    assert_eq!(found.data[0].embedding, [0.75_f64]);
}

#[rstest]
#[case::explicit(r#"{"encoding_format":"float"}"#, Some("float"))]
#[case::environment("{}", Some("base64"))]
#[case::disabled(r#"{"encoding_format":" None "}"#, None)]
#[tokio::test]
async fn embedder_openai_resolves_encoding_after_drops(
    #[case] options: &str,
    #[case] expected: Option<&'static str>,
) {
    let route = post(move |Json(body): Json<RequestMap>| async move {
        let format = expected.map(|value| ModelValue::Text(value.to_owned()));
        assert_eq!(body.get("encoding_format"), format.as_ref());
        assert!(!body.contains_key("user"));
        r#"{"data":[{"embedding":[0.75]}]}"#
    });
    let (base, _server) = serve_routes(Router::new().route("/embeddings", route)).await;
    let inputs = deps(&[
        ("OPENAI_API_KEY", "unused"),
        ("LITELLM_DEFAULT_EMBEDDING_ENCODING_FORMAT", "base64"),
        ("OPENAI_API_BASE", &base),
    ]);
    let mut args: RequestMap = serde_json::from_str(r#"{"model":"text-embedding-3-small","input":"hello","timeout":1,"user":"caller","additional_drop_params":["encoding_format","user"]}"#).unwrap();
    args.extend(serde_json::from_str::<RequestMap>(options).unwrap());
    let response = Providers::new(&inputs).embed(args).await.unwrap();
    assert_eq!(response.data[0].embedding, [0.75_f64]);
}

#[tokio::test]
async fn embedder_reuses_tokenizer_on_blocking_worker() {
    let tokens = deps(&[]).tokens;
    let encoding = tokens.encoding().await.unwrap();
    let cached = tokens.encoding().await.unwrap();
    assert!(ptr::eq(encoding, cached));
    let engine = encoding.clone();
    let async_thread = thread::current().id();
    let (thread_id, count) = tokens
        .worker
        .run(move || {
            (
                thread::current().id(),
                engine.encode("hello there world").unwrap().len(),
            )
        })
        .await
        .unwrap();
    assert_ne!(thread_id, async_thread);
    assert_eq!(count, 3_usize);
}
#[rstest]
#[case::vllm_direct("hosted_vllm", false, r#"["hello"]"#)]
#[case::vllm_routed("hosted_vllm", true, r#"["hello"]"#)]
#[case::xinference_direct("xinference", false, r#""hello""#)]
#[case::xinference_routed("xinference", true, r#""hello""#)]
#[tokio::test]
async fn embedder_self_hosted_adapters(
    #[case] provider: &str,
    #[case] routed: bool,
    #[case] expected: &'static str,
) {
    let route = post(
        move |headers: HeaderMap, Json(body): Json<RequestMap>| async move {
            assert_eq!(headers["authorization"], "Bearer embed-test");
            assert_eq!(body["model"].as_str(), Some("native-embed"));
            assert_eq!(serde_json::to_string(&body["input"]).unwrap(), expected);
            r#"{"object":"list","model":"native-embed","data":[{"object":"embedding","index":0,"embedding":[0.75]}],"usage":{"prompt_tokens":1,"total_tokens":1}}"#
        },
    );
    let (base, _server) = serve_routes(Router::new().route("/embeddings", route)).await;
    let mut inputs = runtime(&base);
    let models = Arc::new(Models::default());
    let qualified = format!("{provider}/native-embed");
    let (settings, _routing) = if routed {
        install(&models, &base);
        models.0.lock().unwrap().as_mut().unwrap().litellm_params =
            deployment(&qualified, &base, Some("embed-test"));
        (REDIS.to_owned(), Some(attach(&mut inputs, &models)))
    } else {
        let cache_params =
            format!(r#""redis_semantic_cache_embedding_model":"{qualified}","redis_url"#);
        (REDIS.replace("redis_url", &cache_params), None)
    };
    let SemanticBackend::Redis(cache, _) = build(&settings, &inputs) else {
        panic!("expected Redis");
    };
    assert_eq!(
        cache.embedder.embed("hello", None).await.unwrap(),
        [0.75_f32]
    );
}
