use std::io;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::routing::post;
use betterlite_error::openai::body::OpenaiErrorBody;
use futures_util::stream::{once, pending};
use rstest::rstest;
use serde::Deserialize;
use tokio::time::{Instant, sleep, timeout};
use tower::ServiceExt as _;

use super::{AIPLATFORM, MASTER_KEY, answered, bare, keyed_state, loaded, mount, mounted, ports};
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::auth::auth_identity::AuthContext;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::{router, state_for};

const PUBLIC: &str = "general_settings:\n  public_routes: ['/azure/*', '/milvus/*']\n";

#[derive(Deserialize)]
struct Denial {
    error: OpenaiErrorBody,
}

fn upload(path: &str, body: Body) -> Request {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .unwrap()
}

#[rstest]
#[case::vertex(AIPLATFORM)]
#[case::alias("/vertex-ai/v1/predict")]
#[case::discovery("/vertex_ai/discovery/v1/search")]
#[case::live("/vertex_ai/live")]
#[case::azure("/azure/openai/chat/completions")]
#[case::azure_ai("/azure_ai/indexes")]
#[case::milvus("/milvus/v2/vectordb/entities/search")]
#[case::vertex_batches("/vertex_ai/v1/batches")]
#[case::alias_batches("/vertex-ai/v1/batches")]
#[case::azure_batches("/azure/v1/batches")]
#[case::azure_ai_batches("/azure_ai/v1/batches")]
#[case::milvus_batches("/milvus/v1/batches")]
#[case::vertex_files("/vertex_ai/v1/files")]
#[case::alias_files("/vertex-ai/v1/files")]
#[case::azure_files("/azure/v1/files")]
#[case::azure_ai_files("/azure_ai/v1/files")]
#[case::milvus_files("/milvus/v1/files")]
#[tokio::test(start_paused = true)]
async fn stalled_bodies_expire_during_key_auth(#[case] path: &str) {
    let app = router(keyed_state(), Router::new(), Router::new());
    assert_timeout(app, path).await;
}

#[tokio::test(start_paused = true)]
async fn public_uploads_still_have_the_intake_deadline() {
    let app = router(state_for(&loaded(PUBLIC)), Router::new(), Router::new());
    assert_timeout(app, "/milvus/v2/vectordb/entities/search").await;
}

async fn assert_timeout(app: Router, path: &str) {
    let stream = pending::<Result<Bytes, io::Error>>();
    let call = app.oneshot(upload(path, Body::from_stream(stream)));
    let start = Instant::now();
    let response = timeout(Duration::from_secs(91), call)
        .await
        .unwrap()
        .unwrap();
    assert!(start.elapsed() >= Duration::from_secs(90));
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let denial: Denial = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(denial.error.kind.as_deref(), Some("invalid_request_error"));
    assert_eq!(denial.error.code.as_deref(), Some("408"));
}

#[tokio::test]
async fn unreadable_public_uploads_stop_before_the_handler() {
    let app = router(state_for(&loaded(PUBLIC)), Router::new(), Router::new());
    let failed = once(async { Err::<Bytes, io::Error>(io::Error::other("broken body")) });
    let request = upload("/azure/openai/chat/completions", Body::from_stream(failed));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn unsupported_media_has_a_typed_client_error() {
    let mut request = bare("POST", "/milvus/search", &[("content-type", "text/plain")]);
    request.extensions_mut().insert(ports::key());
    let (status, text) = answered(&mounted(), request).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{text}");
    let denial: Denial = serde_json::from_str(&text).unwrap();
    assert_eq!(denial.error.kind.as_deref(), Some("invalid_request_error"));
    assert_eq!(denial.error.param.as_deref(), Some("request_body"));
    assert_eq!(denial.error.code.as_deref(), Some("415"));
}

#[rstest]
#[case::milvus(
    "/milvus/v2/vectordb/entities/search",
    400,
    "Collection name is required"
)]
#[case::azure("/azure/openai/chat/completions", 500, "AZURE_API_BASE")]
#[tokio::test]
async fn public_uploads_reach_the_handler_without_a_key(
    #[case] path: &str,
    #[case] status: u16,
    #[case] detail: &str,
) {
    let settings = format!("{PUBLIC}  master_key: {MASTER_KEY}\n");
    let app = router(state_for(&loaded(&settings)), Router::new(), Router::new());
    let mut request = upload(path, Body::from("{}"));
    request.headers_mut().remove(header::AUTHORIZATION);
    let (actual, text) = answered(&app, request).await;
    assert_eq!(actual.as_u16(), status, "{text}");
    assert!(text.contains(detail), "{text}");
}

async fn slow_provider(request: Request) -> StatusCode {
    assert!(request.extensions().get::<AuthContext>().is_some());
    sleep(Duration::from_secs(95)).await;
    let body = to_bytes(request.into_body(), 4096).await.unwrap();
    assert_eq!(body.as_ref(), b"{}");
    StatusCode::ACCEPTED
}

#[rstest]
#[case::collection("/azure/v1/batches")]
#[case::family("/azure/v1/batches/job/cancel")]
#[tokio::test(start_paused = true)]
async fn intake_ends_before_a_slow_provider(#[case] path: &str) {
    let state = state_for(&loaded(PUBLIC));
    let ps = PassThroughState::new(&state).unwrap();
    let provider = Router::new()
        .route("/{provider}/v1/batches", post(slow_provider))
        .route("/{provider}/v1/batches/{*batch_id}", post(slow_provider));
    let app = with_key_auth(mount(provider, &ps), &state);
    let stream = once(async {
        sleep(Duration::from_secs(89)).await;
        Ok::<Bytes, io::Error>(Bytes::from_static(b"{}"))
    });
    let start = Instant::now();
    let response = app
        .oneshot(upload(path, Body::from_stream(stream)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(start.elapsed() >= Duration::from_secs(184));
}

#[rstest]
#[case::vertex("HEAD", AIPLATFORM)]
#[case::discovery("TRACE", "/vertex_ai/discovery/v1/search")]
#[case::live("OPTIONS", "/vertex_ai/live")]
#[case::azure("OPTIONS", "/azure/openai/deployments")]
#[case::azure_ai("TRACE", "/azure_ai/indexes")]
#[case::milvus("HEAD", "/milvus/v2/vectordb/entities/search")]
#[tokio::test]
async fn unsupported_methods_are_refused_before_key_auth(#[case] method: &str, #[case] path: &str) {
    let app = router(keyed_state(), Router::new(), Router::new());
    let response = app.oneshot(bare(method, path, &[])).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        response.headers().get(header::ALLOW).unwrap(),
        "GET, POST, PUT, DELETE, PATCH"
    );
}

#[rstest]
#[case::files("/azure/v1/files", "POST")]
#[case::batches("/vertex_ai/v1/batches", "POST")]
#[case::escaped_collection("/milvus/v1%2F%62atches", "POST")]
#[case::batch("/vertex_ai/v1/batches/777", "GET")]
#[case::empty("/azure/v1/files/", "GET")]
#[case::content("/azure_ai/v1/%66iles/id/content", "GET")]
#[case::cancel("/vertex-ai/v1/batches/777%2Fcancel", "GET")]
#[tokio::test]
async fn the_first_native_match_supplies_allow(
    #[case] path: &str,
    #[case] first: &str,
    #[values("HEAD", "TRACE", "OPTIONS")] method: &str,
) {
    let app = router(keyed_state(), Router::new(), Router::new());
    let reply = app.oneshot(bare(method, path, &[])).await.unwrap();
    assert_eq!(reply.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.headers().get(header::ALLOW).unwrap(), first);
}
