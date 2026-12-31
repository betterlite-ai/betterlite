use std::io;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Path;
use axum::http::{Request, StatusCode, header};
use axum::middleware::{from_fn, from_fn_with_state};
use axum::routing::post;
use betterlite_config::loader::EnvironmentLookup as _;
use futures_util::future::join;
use futures_util::stream::{once, pending};
use rstest::rstest;
use tokio::sync::{Barrier, Semaphore};
use tokio::time::{Instant, sleep, timeout};
use tower::ServiceExt as _;

use super::{
    AGENT_ENDPOINT, BEDROCK_ALLOW, Denial, Detail, MASTER, MASTER_KEY, OPERATION_PATH, SDK_PATH,
    STREAM_MEMBER, booted, call, live, loaded, state_for,
};
use crate::app::pass_through::mount;
use crate::app::pass_through::routes::aws_speech::adapters::LiveRegions;
use crate::app::pass_through::routes::aws_speech::with_live_regions;
use crate::auth::route_match;
use crate::bedrock_comprehend_routes::COMPREHEND_OPERATION_ROUTE;

const NOT_OBJECT: &str = "Request body must be a JSON object";
const PUBLIC: &str = "general_settings:\n  public_routes: ['/comprehendmedical/*']\n";

#[rstest]
#[case::bedrock(AGENT_ENDPOINT)]
#[case::operation(OPERATION_PATH)]
#[case::sdk(SDK_PATH)]
#[tokio::test]
async fn supported_methods_require_the_configured_key(#[case] path: &str) {
    let app = booted(&state_for(&loaded(MASTER)));
    let request = Request::post(path).body(Body::from("{}")).unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let denial: Denial = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(denial.error.kind.as_deref(), Some("auth_error"));
    assert_eq!(denial.error.code.as_deref(), Some("401"));
}

#[rstest]
#[case::head("HEAD", AGENT_ENDPOINT, BEDROCK_ALLOW)]
#[case::trace("TRACE", AGENT_ENDPOINT, BEDROCK_ALLOW)]
#[case::operation("PUT", OPERATION_PATH, "POST")]
#[case::sdk("GET", SDK_PATH, "POST")]
#[tokio::test]
async fn the_bare_mount_keeps_the_same_allowed_methods(
    #[case] method: &str,
    #[case] path: &str,
    #[case] allow: &str,
) {
    let app = mount(Router::new(), &state_for(&loaded(MASTER)));
    let reply = call(app, method, path, None, "{}").await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.allow.as_deref(), Some(allow));
}

#[rstest]
#[case::array(OPERATION_PATH, "application/x-protobuf", b"[1]", NOT_OBJECT)]
#[case::scalar(SDK_PATH, "application/protobuf; charset=utf-8", b"false", NOT_OBJECT)]
#[case::invalid(
    OPERATION_PATH,
    "application/protobuf",
    b"{",
    "the request body is not valid JSON"
)]
#[case::unreadable(
    SDK_PATH,
    "application/x-protobuf",
    b"\xff",
    "the request body is not valid JSON"
)]
#[case::object(
    SDK_PATH,
    "application/x-protobuf",
    br#"{"stream":null}"#,
    STREAM_MEMBER
)]
#[tokio::test]
async fn comprehend_checks_json_even_when_auth_parses_binary(
    #[case] path: &str,
    #[case] content_type: &str,
    #[case] bytes: &'static [u8],
    #[case] expected: &str,
) {
    let state = state_for(&loaded(MASTER));
    live(&state, &[("AWS_REGION_NAME", "us-east-1")]).await;
    let request = Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, content_type)
        .header("x-amz-target", "ComprehendMedical_20181030.DetectPHI")
        .body(Body::from(bytes))
        .unwrap();
    let response = booted(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let answer: Detail = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer.detail, expected);
}

#[rstest]
#[case::bedrock(AGENT_ENDPOINT, MASTER)]
#[case::operation(OPERATION_PATH, MASTER)]
#[case::sdk(SDK_PATH, MASTER)]
#[case::public(OPERATION_PATH, PUBLIC)]
#[tokio::test(start_paused = true)]
async fn stalled_uploads_expire_at_the_pass_through_deadline(
    #[case] path: &str,
    #[case] config: &str,
) {
    let state = state_for(&loaded(config));
    live(&state, &[("AWS_REGION_NAME", "us-east-1")]).await;
    let app = booted(&state);
    let body = Body::from_stream(pending::<Result<Bytes, io::Error>>());
    let request = Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .unwrap();
    let started = Instant::now();
    let answered = timeout(Duration::from_secs(91), app.oneshot(request)).await;
    let response = answered.unwrap().unwrap();
    assert!(started.elapsed() >= Duration::from_secs(90));
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let denial: Denial = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(denial.error.kind.as_deref(), Some("invalid_request_error"));
    assert_eq!(denial.error.code.as_deref(), Some("408"));
}

#[tokio::test]
async fn public_routes_check_body_errors_before_dispatch() {
    let app = booted(&state_for(&loaded(PUBLIC)));
    let failed = once(async { Err::<Bytes, io::Error>(io::Error::other("upload failed")) });
    let request = Request::post(OPERATION_PATH)
        .body(Body::from_stream(failed))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let denial: Denial = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(denial.error.code.as_deref(), Some("400"));
}

#[tokio::test(start_paused = true)]
async fn the_intake_deadline_ends_before_bounded_region_lookups() {
    let state = state_for(&loaded(MASTER));
    // An exhausted pool makes every read wait for its own slot deadline.
    let regions = Arc::new(LiveRegions {
        secrets: state.shared.live_secrets.clone(),
        tasks: state.shared.http.tracker.clone(),
        slots: Arc::new(Semaphore::new(0)),
    });
    let app = Router::new()
        .route(
            COMPREHEND_OPERATION_ROUTE,
            post(|| async { StatusCode::ACCEPTED }),
        )
        .route_layer(from_fn_with_state(regions, with_live_regions))
        .layer(from_fn(route_match::stage));
    let upload = once(async {
        sleep(Duration::from_secs(85)).await;
        Ok::<Bytes, io::Error>(Bytes::from_static(b"{}"))
    });
    let request = Request::post(OPERATION_PATH)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .body(Body::from_stream(upload))
        .unwrap();
    let started = Instant::now();
    let answered = timeout(Duration::from_secs(116), app.oneshot(request)).await;
    let response = answered.unwrap().unwrap();
    assert!(started.elapsed() >= Duration::from_secs(115));
    assert_eq!(response.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn overlapping_requests_keep_their_own_region_across_reload() {
    let state = state_for(&loaded(MASTER));
    live(&state, &[("AWS_REGION_NAME", "us-east-1")]).await;
    let regions = Arc::new(LiveRegions {
        secrets: state.shared.live_secrets.clone(),
        tasks: state.shared.http.tracker.clone(),
        slots: Arc::new(Semaphore::new(1)),
    });
    let reader = Arc::clone(&regions);
    let barrier = Arc::new(Barrier::new(2));
    let waiting = Arc::clone(&barrier);
    let handler = move |Path(operation): Path<String>| async move {
        if operation == "DetectPHI" {
            // Pause after resolution until a second request has read the reloaded region.
            waiting.wait().await;
            waiting.wait().await;
        }
        reader.lookup("AWS_REGION_NAME").unwrap()
    };
    let app = Router::new()
        .route(COMPREHEND_OPERATION_ROUTE, post(handler))
        .route_layer(from_fn_with_state(regions, with_live_regions));
    let first = call(app.clone(), "POST", OPERATION_PATH, None, "{}");
    let second = async {
        barrier.wait().await;
        live(&state, &[("AWS_REGION_NAME", "eu-west-1")]).await;
        let reply = call(app, "POST", "/comprehendmedical/InferRxNorm", None, "{}").await;
        barrier.wait().await;
        reply
    };
    let (before, after) = timeout(Duration::from_secs(10), join(first, second))
        .await
        .unwrap();
    assert_eq!(before.body.as_slice(), b"us-east-1");
    assert_eq!(after.body.as_slice(), b"eu-west-1");
}
