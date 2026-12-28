#![cfg(test)]

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode, Uri},
    routing::{MethodRouter, post},
};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_models::decisions::Json as ModelValue;
use betterlite_router::semantic_embeddings::EmbeddingFailure as _;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_vertex::credential_sources::sdk::SystemClock;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use betterlite_vertex::token_cache::state::TokenState;
use rstest::rstest;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use super::{
    Models, Providers, REDIS, SemanticBackend, SemanticDeps, attach, build, deployment, deps,
    install, serve_routes,
};
use crate::semantic_cache::dispatch::vertex::VertexRuntime;

struct Credentials;

type Pending<'call, Output> =
    Pin<Box<dyn Future<Output = Result<Output, CredentialCacheError>> + Send + 'call>>;

impl CredentialExecutor for Credentials {
    fn load<'call>(
        &'call self,
        _credentials: Option<&'call ConfiguredCredentials>,
        project: Option<&'call str>,
    ) -> Pending<'call, LoadedCredential> {
        Box::pin(async move {
            let project_id = project.map(str::to_owned);
            let credential = CredentialSnapshot {
                token: Some(SecretString::from("vertex-test-token")),
                state: Some(TokenState::Fresh),
                expires_at: None,
                expired: None,
                valid: None,
                quota_project_id: None,
                project_id: project_id.clone(),
            };
            Ok(LoadedCredential {
                credential: Some(Arc::new(credential)),
                project: project_id,
            })
        })
    }

    fn refresh<'call>(
        &'call self,
        _credential: &'call CredentialSnapshot,
    ) -> Pending<'call, CredentialSnapshot> {
        panic!("the fixture token is fresh")
    }
}

fn prediction(routed: bool, project: &'static str) -> MethodRouter {
    post(
        move |uri: Uri, headers: HeaderMap, Json(body): Json<RequestMap>| async move {
            let expected = format!(
                "/v1/projects/{project}/locations/us-central1/publishers/google/models/text-embedding-005:predict"
            );
            assert_eq!(uri.path(), expected);
            assert_eq!(headers["authorization"], "Bearer vertex-test-token");
            let instances = serde_json::from_str::<ModelValue>(r#"[{"content":"hello"}]"#).unwrap();
            assert_eq!(body["instances"], instances);
            if routed {
                assert!(
                    serde_json::to_string(&body["parameters"])
                        .unwrap()
                        .contains(r#""outputDimensionality":2"#)
                );
            }
            r#"{"predictions":[{"embeddings":{"values":[0.75,0.25],"statistics":{"token_count":2,"truncated":false}}}]}"#
        },
    )
}

#[rstest]
#[case::direct(false, "default-project")]
#[case::routed(true, "selected-project")]
#[tokio::test]
async fn embedder_vertex_text_prediction(#[case] routed: bool, #[case] project: &'static str) {
    let app = Router::new().fallback_service(prediction(routed, project));
    let (base, _server) = serve_routes(app).await;
    let mut inputs = vertex_inputs(&base);
    let models = Arc::new(Models::default());
    let text = if routed {
        install(&models, &base);
        let mut fields = deployment("vertex_ai/text-embedding-005", &base, None);
        fields.extend(
            serde_json::from_str::<RequestMap>(
                r#"{"vertex_ai_project":"selected-project","dimensions":2}"#,
            )
            .unwrap(),
        );
        models.0.lock().unwrap().as_mut().unwrap().litellm_params = fields;
        REDIS.to_owned()
    } else {
        REDIS.replace(
            "redis_url",
            r#"redis_semantic_cache_embedding_model":"vertex_ai/text-embedding-005","redis_url"#,
        )
    };
    let _routing = routed.then(|| attach(&mut inputs, &models));
    let SemanticBackend::Redis(cache, _) = build(&text, &inputs) else {
        panic!("expected Redis");
    };
    assert_eq!(
        cache.embedder.embed("hello", None).await.unwrap(),
        [0.75_f32, 0.25_f32]
    );
}

#[rstest]
#[case::requester(
    r#"{"metadata":{"requester_metadata":{"team":"customer"}}}"#,
    "customer"
)]
#[case::sdk_requester(r#"{"litellm_metadata":{"requester_metadata":{"team":"sdk"}}}"#, "sdk")]
#[case::explicit(
    r#"{"metadata":{"requester_metadata":{"team":"customer"}},"labels":{"team":"explicit"}}"#,
    "explicit"
)]
#[tokio::test]
async fn embedder_vertex_requester_labels(#[case] supplied: &str, #[case] team: &'static str) {
    let route = post(move |Json(body): Json<RequestMap>| async move {
        let label = ModelValue::Object(RequestMap::from([(
            "team".to_owned(),
            ModelValue::Text(team.to_owned()),
        )]));
        assert_eq!(body["labels"], label);
        r#"{"predictions":[{"embeddings":{"values":[0.75],"statistics":{"token_count":1,"truncated":false}}}]}"#
    });
    let (base, _server) = serve_routes(Router::new().fallback_service(route)).await;
    let mut inputs = vertex_inputs(&base);
    let models = Arc::new(Models::default());
    install(&models, &base);
    let mut fields = deployment("vertex_ai/text-embedding-005", &base, None);
    let mut arguments: RequestMap = serde_json::from_str(supplied).unwrap();
    let metadata = arguments
        .shift_remove("metadata")
        .map(|value| serde_json::from_value(serde_json::to_value(value).unwrap()).unwrap());
    fields.extend(arguments);
    models.0.lock().unwrap().as_mut().unwrap().litellm_params = fields;
    let _routing = attach(&mut inputs, &models);
    let SemanticBackend::Redis(cache, _) = build(REDIS, &inputs) else {
        panic!("expected Redis");
    };
    assert_eq!(
        cache
            .embedder
            .embed("hello", metadata.as_ref())
            .await
            .unwrap(),
        [0.75_f32]
    );
}

fn vertex_inputs(base: &str) -> SemanticDeps {
    let mut inputs = deps(&[("VERTEXAI_API_BASE", base)]);
    let config = ConfigLoader {
        lookup: inputs.env.clone(),
    }
    .load("litellm_settings: {vertex_project: default-project, vertex_location: us-central1}")
    .unwrap();
    inputs.vertex = Some(Arc::new(VertexRuntime::new(
        &config,
        Arc::new(SystemClock),
        Arc::new(Credentials),
        TaskTracker::new(),
    )));
    inputs
}

#[rstest]
#[case::float(r#"{"encoding_format":"float"}"#, false)]
#[case::user(r#"{"user":"customer"}"#, true)]
#[tokio::test]
async fn embedder_vertex_checks_standard_parameters(#[case] options: &str, #[case] rejects: bool) {
    let app = Router::new().fallback_service(prediction(false, "default-project"));
    let (base, _server) = serve_routes(app).await;
    let inputs = vertex_inputs(&base);
    let mut args: RequestMap = serde_json::from_str(
        r#"{"model":"vertex_ai/text-embedding-005","input":"hello","timeout":1}"#,
    )
    .unwrap();
    args.extend(serde_json::from_str::<RequestMap>(options).unwrap());
    let result = Providers::new(&inputs).embed(args).await;
    if rejects {
        let Err(error) = result else {
            panic!("expected unsupported user");
        };
        assert!(error.to_string().contains("user"));
    } else {
        assert_eq!(result.unwrap().data[0].embedding, [0.75_f64, 0.25_f64]);
    }
}

#[rstest]
#[case::prediction("vertex_ai/text-embedding-005")]
#[case::embed_content("vertex_ai/gemini-embedding-2-preview")]
#[tokio::test]
async fn embedder_vertex_preserves_provider_status(#[case] model: &str) {
    let route = post(|| async { StatusCode::TOO_MANY_REQUESTS });
    let (base, _server) = serve_routes(Router::new().fallback_service(route)).await;
    let inputs = vertex_inputs(&base);
    let mut args: RequestMap = serde_json::from_str(r#"{"input":"hello","timeout":1}"#).unwrap();
    args.insert("model".to_owned(), ModelValue::Text(model.to_owned()));
    let Err(error) = Providers::new(&inputs).embed(args).await else {
        panic!("expected status from Vertex");
    };
    assert_eq!(error.status_code(), Some(429_u16));
}

#[tokio::test]
async fn embedder_vertex_rejects_unsupported_encoding() {
    let inputs = vertex_inputs("http://127.0.0.1:1");
    let args = serde_json::from_str(r#"{"model":"vertex_ai/text-embedding-005","input":"hello","timeout":1,"encoding_format":"base64"}"#).unwrap();
    let Err(error) = Providers::new(&inputs).embed(args).await else {
        panic!("expected rejected encoding");
    };
    assert!(error.to_string().contains("encoding_format"));
}

#[rstest]
#[case::global(true, false)]
#[case::per_call(false, true)]
#[tokio::test]
async fn embedder_vertex_drops_unsupported_encoding(#[case] global: bool, #[case] call_drop: bool) {
    let app = Router::new().fallback_service(prediction(false, "default-project"));
    let (base, _server) = serve_routes(app).await;
    let mut inputs = vertex_inputs(&base);
    inputs.drop_params = global;
    let mut args: RequestMap = serde_json::from_str(r#"{"model":"vertex_ai/text-embedding-005","input":"hello","timeout":1,"encoding_format":"base64"}"#).unwrap();
    args.insert("drop_params".to_owned(), ModelValue::Bool(call_drop));
    let reply = Providers::new(&inputs).embed(args).await.unwrap();
    assert_eq!(reply.data[0].embedding, [0.75_f64, 0.25_f64]);
}
