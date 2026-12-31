#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::adapters::LiveModelNames;
use crate::api::proxy_endpoint_support::ModelNameCatalog as _;
use crate::routes::tests::{router, state_in};
use crate::state::ServerState;

const MASTER_KEY: &str = "sk-vgw-master";
const MASTER: &str = "general_settings:\n  master_key: sk-vgw-master\n";
const ROUTED: &str = "general_settings:\n  master_key: sk-vgw-master\nmodel_list:\n  - model_name: vgw-gigachat\n    litellm_params:\n      model: gigachat/GigaChat-2\n      api_base: http://127.0.0.1:9\n";
const VLLM_BASE_MISSING: &str = "Provider vllm api base not found";
const MODEL_REQUIRED: &str = "Model is required in request body";
const NO_CREDENTIALS: &str =
    "GigaChat credentials are not set: fill in GIGACHAT_CREDENTIALS or GIGACHAT_API_KEY";

#[derive(Deserialize)]
struct TextDetail {
    detail: String,
}

#[derive(Deserialize)]
struct ErrorDetail {
    detail: ErrorText,
}

#[derive(Deserialize)]
struct ErrorText {
    error: String,
}

#[derive(Deserialize)]
struct Envelope {
    error: EnvelopeBody,
}

#[derive(Deserialize)]
struct EnvelopeBody {
    message: String,
}

// what each handler answers when its provider is not configured, which the fallback's {"detail": "Not Found"} never is
enum Answer {
    Detail(&'static str),
    Error(&'static str),
    AnyError,
}

struct Reply {
    status: StatusCode,
    allow: Option<String>,
    body: Vec<u8>,
}

fn server(yaml: &str, environment: BTreeMap<String, String>) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap();
    state_in(&config, environment)
}

fn booted(state: &Arc<ServerState>) -> Router {
    router(Arc::clone(state), Router::new(), Router::new())
}

async fn call(app: Router, request: Request<Body>) -> Reply {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let allow = response
        .headers()
        .get(header::ALLOW)
        .map(|value| value.to_str().unwrap().to_owned());
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        allow,
        body: body.to_vec(),
    }
}

fn keyed(method: &str, path: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .body(Body::empty())
        .unwrap()
}

#[rstest]
#[case::vllm(
    "/vllm/v1/models",
    StatusCode::NOT_FOUND,
    Answer::Detail(VLLM_BASE_MISSING)
)]
#[case::vllm_root("/vllm/", StatusCode::NOT_FOUND, Answer::Detail(VLLM_BASE_MISSING))]
#[case::gigachat(
    "/gigachat/chat/completions",
    StatusCode::BAD_REQUEST,
    Answer::Error(MODEL_REQUIRED)
)]
#[case::gigachat_embeddings(
    "/gigachat/embeddings",
    StatusCode::BAD_REQUEST,
    Answer::Error(MODEL_REQUIRED)
)]
#[case::gigachat_root(
    "/gigachat/",
    StatusCode::INTERNAL_SERVER_ERROR,
    Answer::Error(NO_CREDENTIALS)
)]
#[case::watsonx(
    "/watsonx/ml/v1/text/generation",
    StatusCode::INTERNAL_SERVER_ERROR,
    Answer::AnyError
)]
#[case::watsonx_root("/watsonx/", StatusCode::INTERNAL_SERVER_ERROR, Answer::AnyError)]
#[tokio::test]
async fn registration_each_path_reaches_its_handler_with_the_five_methods(
    #[case] path: &str,
    #[case] status: StatusCode,
    #[case] answer: Answer,
    #[values("GET", "POST", "PUT", "DELETE", "PATCH")] method: &str,
) {
    let app = booted(&server(MASTER, BTreeMap::new()));
    let reply = call(app, keyed(method, path)).await;
    assert_eq!(reply.status, status);
    match answer {
        Answer::Detail(text) => {
            let parsed: TextDetail = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(parsed.detail, text);
        }
        Answer::Error(text) => {
            let parsed: ErrorDetail = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(parsed.detail.error, text);
        }
        Answer::AnyError => {
            let parsed: ErrorDetail = serde_json::from_slice(&reply.body).unwrap();
            assert!(!parsed.detail.error.is_empty());
        }
    }
}

#[rstest]
#[case::vllm("/vllm/v1/models")]
#[case::gigachat("/gigachat/chat/completions")]
#[case::watsonx("/watsonx/ml/v1/text/generation")]
#[tokio::test]
async fn registration_head_is_refused_with_the_listed_methods(#[case] path: &str) {
    let app = booted(&server(MASTER, BTreeMap::new()));
    let reply = call(app, keyed("HEAD", path)).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        reply.allow.as_deref(),
        Some("GET, POST, PUT, DELETE, PATCH")
    );
}

#[rstest]
#[case::vllm("/vllm/v1/models")]
#[case::gigachat("/gigachat/chat/completions")]
#[case::watsonx("/watsonx/ml/v1/text/generation")]
#[tokio::test]
async fn registration_an_unlisted_method_is_refused(#[case] path: &str) {
    let app = booted(&server(MASTER, BTreeMap::new()));
    let reply = call(app, keyed("TRACE", path)).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    let parsed: TextDetail = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(parsed.detail, "Method Not Allowed");
}

#[rstest]
#[case::vllm("/vllm/v1/models")]
#[case::gigachat("/gigachat/chat/completions")]
#[case::watsonx("/watsonx/ml/v1/text/generation")]
#[tokio::test]
async fn registration_each_path_needs_a_key(#[case] path: &str) {
    let app = booted(&server(MASTER, BTreeMap::new()));
    let request = Request::post(path).body(Body::empty()).unwrap();
    let reply = call(app, request).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

// one merge beside the other families: the config routes and the configured fallback still answer in the same app
#[tokio::test]
async fn registration_merges_beside_the_other_families() {
    let app = booted(&server(MASTER, BTreeMap::new()));
    let config = call(app.clone(), keyed("GET", "/config/pass_through_endpoint")).await;
    assert_eq!(config.status, StatusCode::INTERNAL_SERVER_ERROR);
    let sibling = call(app.clone(), keyed("GET", "/vllmx/v1/models")).await;
    assert_eq!(sibling.status, StatusCode::NOT_FOUND);
    let missing: TextDetail = serde_json::from_slice(&sibling.body).unwrap();
    assert_eq!(missing.detail, "Not Found");
    let vllm = call(app, keyed("GET", "/vllm/v1/models")).await;
    let answered: TextDetail = serde_json::from_slice(&vllm.body).unwrap();
    assert_eq!(answered.detail, VLLM_BASE_MISSING);
}

#[tokio::test]
async fn registration_model_names_follow_the_installed_router() {
    let state = server(ROUTED, BTreeMap::new());
    let names = LiveModelNames {
        views: Arc::clone(&state.shared.router_views),
    };
    assert_eq!(names.model_names().unwrap(), Vec::<String>::new());
    let installed = state.shared.router_views.handle.install_from_config(
        &state.config,
        false,
        RouterConstruction::default(),
    );
    assert!(installed.unwrap());
    assert_eq!(
        names.model_names().unwrap(),
        vec!["vgw-gigachat".to_owned()]
    );
}

// the router model reaches the pipeline, the closed port fails the call, and the route answers the handled exception
#[tokio::test]
async fn registration_a_router_model_failure_answers_the_handled_exception() {
    let environment = BTreeMap::from([(
        "GIGACHAT_ACCESS_TOKEN".to_owned(),
        "vgw-gigachat-token".to_owned(),
    )]);
    let state = server(ROUTED, environment);
    let installed = state.shared.router_views.handle.install_from_config(
        &state.config,
        false,
        RouterConstruction::default(),
    );
    assert!(installed.unwrap());
    let request = Request::post("/gigachat/chat/completions")
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"model": "vgw-gigachat", "messages": [{"role": "user", "content": "Say hello."}]}"#,
        ))
        .unwrap();
    let reply = call(booted(&state), request).await;
    assert!(reply.status.is_server_error() || reply.status.is_client_error());
    let parsed: Envelope = serde_json::from_slice(&reply.body).unwrap();
    assert!(!parsed.error.message.is_empty());
}
