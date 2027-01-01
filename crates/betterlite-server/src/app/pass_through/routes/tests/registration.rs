use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::State;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use betterlite_config::loader::ConfigLoader;
use futures_util::StreamExt as _;
use futures_util::stream::{iter, pending};
use rstest::rstest;
use serde::Deserialize;
use tokio::time::{sleep, timeout};
use tower::ServiceExt as _;

use super::install;
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::app::pass_through::{bound_fallback, mount, mount_public};
use crate::routes::tests::{router, state_for};
use crate::server::listener::{ListenerOptions, Listening, TlsFiles};
use crate::state::ServerState;

const MASTER_KEY: &str = "sk-pass-through-master";
const MASTER: &str = "general_settings:\n  master_key: sk-pass-through-master\n";
const POST_ONLY: &str = r#"{"path": "/registration-post-only", "target": "http://127.0.0.1:9/post-only", "methods": ["POST"]}"#;
const PROJECT_RELAY: &str = r#"{"path": "/project/registration-relay", "target": "http://127.0.0.1:9/relay", "methods": ["POST"]}"#;

#[derive(Deserialize)]
struct Detail {
    detail: String,
}

struct Reply {
    status: StatusCode,
    allow: Option<String>,
    body: Vec<u8>,
}

fn server() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(MASTER)
    .unwrap();
    state_for(&config)
}

fn booted(state: &Arc<ServerState>) -> Router {
    router(Arc::clone(state), Router::new(), Router::new())
}

async fn call(app: Router, method: &str, path: &str, key: Option<&str>) -> Reply {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(secret) = key {
        request = request.header(header::AUTHORIZATION, format!("Bearer {secret}"));
    }
    let response = app
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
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

fn detail(reply: &Reply) -> String {
    serde_json::from_slice::<Detail>(&reply.body)
        .unwrap()
        .detail
}

#[rstest]
#[case::list("GET", "/config/pass_through_endpoint")]
#[case::team_list("GET", "/config/pass_through_endpoint/team/team-a")]
#[case::create("POST", "/config/pass_through_endpoint")]
#[case::update("POST", "/config/pass_through_endpoint/endpoint-a")]
#[case::delete("DELETE", "/config/pass_through_endpoint?endpoint_id=endpoint-a")]
#[tokio::test]
async fn config_routes_answer_inside_the_key_auth(#[case] method: &str, #[case] path: &str) {
    let reply = call(booted(&server()), method, path, None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_config_read_needs_a_database() {
    let path = "/config/pass_through_endpoint";
    let reply = call(booted(&server()), "GET", path, Some(MASTER_KEY)).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
}

// the inner write router reads its body under max_request_size_mb, not axum's 2 MiB default
#[tokio::test]
async fn a_config_write_above_two_mib_passes_a_larger_configured_limit() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!("{MASTER}  max_request_size_mb: 4\n"))
    .unwrap();
    let padding = "a".repeat(3 * 0x0010_0000);
    let endpoint = format!(
        r#"{{"path": "/registration-large", "target": "http://127.0.0.1:9/large", "headers": {{"pad": "{padding}"}}}}"#
    );
    let request = Request::post("/config/pass_through_endpoint")
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(endpoint))
        .unwrap();
    let response = booted(&state_for(&config)).oneshot(request).await.unwrap();
    assert_ne!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[rstest]
#[case::without_a_key(None)]
#[case::with_the_master_key(Some(MASTER_KEY))]
#[tokio::test]
async fn an_unknown_path_answers_not_found(#[case] key: Option<&str>) {
    let reply = call(booted(&server()), "GET", "/registration-no-such-route", key).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(detail(&reply), "Not Found");
}

#[tokio::test]
async fn failed_listener_setup_leaves_no_stream_worker() {
    let state = server();
    let tracker = state.shared.audit.tasks.lock().unwrap().clone();
    let initial = tracker.len();
    let app = bare(&state);
    let options = ListenerOptions {
        keep_alive_seconds: 5,
        limit_concurrency: None,
        max_requests: None,
        tls: Some(TlsFiles {
            certfile: PathBuf::new(),
            keyfile: PathBuf::new(),
        }),
    };
    let result = Listening::prepare(&options, Arc::clone(&state.shared.in_flight)).await;
    assert!(result.is_err());
    drop(app);
    assert!(state.shared.pass_through_logging.get().is_none());
    assert_eq!(tracker.len(), initial);
}

#[rstest]
#[case::miss(None, StatusCode::NOT_FOUND, None)]
#[case::wrong_method(Some("GET"), StatusCode::METHOD_NOT_ALLOWED, Some("GET, HEAD"))]
#[case::invalid_allow(Some("GET\n"), StatusCode::METHOD_NOT_ALLOWED, None)]
#[tokio::test(start_paused = true)]
async fn a_late_install_cannot_take_a_stalled_body_after_a_miss(
    #[case] initial: Option<&str>,
    #[case] status: StatusCode,
    #[case] allow: Option<&str>,
) {
    let state = server();
    let path = "/registration-post-only";
    if let Some(method) = initial {
        let verbs = serde_json::to_string(&[method]).unwrap();
        let endpoint =
            format!(r#"{{"path":"{path}","target":"http://127.0.0.1:9/old","methods":{verbs}}}"#);
        install(&state, &endpoint).await;
    }
    let ps = PassThroughState::new(&state).unwrap();
    let body = Body::from_stream(pending::<Result<Bytes, io::Error>>());
    let request = Request::post(path).body(body).unwrap();
    let dispatch = bound_fallback(State(Arc::new(ps)), request);
    install(&state, POST_ONLY).await;
    let reply = timeout(Duration::from_secs(1), dispatch).await.unwrap();
    assert_eq!(reply.status(), status);
    let methods = reply.headers().get(header::ALLOW);
    assert_eq!(methods.map(|value| value.to_str().unwrap()), allow);
    let bytes = to_bytes(reply.into_body(), 1024).await.unwrap();
    let answer: Detail = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(Some(answer.detail.as_str()), status.canonical_reason());
    assert!(state.shared.pass_through_logging.get().is_none());
    assert_eq!(
        stalled(bare(&state), path).await,
        StatusCode::REQUEST_TIMEOUT
    );
}

async fn stalled(app: Router, path: &str) -> StatusCode {
    let body = Body::from_stream(pending::<Result<Bytes, io::Error>>());
    let request = Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .body(body)
        .unwrap();
    let answered = timeout(Duration::from_secs(120), app.oneshot(request));
    answered.await.unwrap().unwrap().status()
}

// Starlette's router answers before user_api_key_auth runs, so the key makes no difference
#[rstest]
#[case::without_a_key(None)]
#[case::with_the_master_key(Some(MASTER_KEY))]
#[tokio::test]
async fn a_configured_endpoint_refuses_other_methods(#[case] key: Option<&str>) {
    let state = server();
    install(&state, POST_ONLY).await;
    let path = "/registration-post-only";
    let reply = call(booted(&state), "GET", path, key).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.allow.as_deref(), Some("POST"));
}

#[tokio::test]
async fn a_configured_project_endpoint_passes_the_gate() {
    let state = server();
    install(&state, PROJECT_RELAY).await;
    let path = "/project/registration-relay";
    let reply = call(booted(&state), "POST", path, Some(MASTER_KEY)).await;
    assert_ne!(reply.status, StatusCode::NOT_FOUND);
    // the target port is closed, so only the configured relay's own failure answers here
    assert_ne!(reply.status, StatusCode::OK);
    let absent = call(
        booted(&state),
        "POST",
        "/project/registration-absent",
        Some(MASTER_KEY),
    )
    .await;
    assert_eq!(absent.status, StatusCode::NOT_FOUND);
    assert_eq!(detail(&absent), "Not Found");
}

#[tokio::test(start_paused = true)]
async fn a_stalled_config_write_answers_request_timeout() {
    let status = stalled(booted(&server()), "/config/pass_through_endpoint").await;
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
}

// each chunk lands inside the idle bound, so the upload runs past the config routes' 30 second deadline
#[tokio::test(start_paused = true)]
async fn a_slow_configured_upload_outlives_the_config_deadline() {
    let state = server();
    install(&state, POST_ONLY).await;
    let chunks = iter([" ", " ", " ", "{}"]).then(|chunk| async move {
        sleep(Duration::from_secs(20)).await;
        Ok::<Bytes, io::Error>(Bytes::from_static(chunk.as_bytes()))
    });
    let request = Request::post("/registration-post-only")
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .body(Body::from_stream(chunks))
        .unwrap();
    let answered = timeout(Duration::from_secs(300), booted(&state).oneshot(request));
    let status = answered.await.unwrap().unwrap().status();
    assert_ne!(status, StatusCode::REQUEST_TIMEOUT);
}

// the fallback reads only a body the table serves, and key auth before it has a deadline
#[rstest]
#[case::configured(booted, "/registration-post-only", StatusCode::REQUEST_TIMEOUT)]
#[case::bare_configured(bare, "/registration-post-only", StatusCode::REQUEST_TIMEOUT)]
#[case::unmapped(bare, "/registration-missing", StatusCode::NOT_FOUND)]
#[case::admitted(booted, "/openai/registration-missing", StatusCode::REQUEST_TIMEOUT)]
#[tokio::test(start_paused = true)]
async fn a_stalled_body_answers_by_what_the_table_serves(
    #[case] app: fn(&Arc<ServerState>) -> Router,
    #[case] path: &str,
    #[case] answer: StatusCode,
) {
    let state = server();
    install(&state, POST_ONLY).await;
    assert_eq!(stalled(app(&state), path).await, answer);
}

fn bare(state: &Arc<ServerState>) -> Router {
    mount(Router::new(), state)
}

#[tokio::test]
async fn a_recognized_route_still_passes_the_gate() {
    let reply = call(booted(&server()), "GET", "/v1/models", Some(MASTER_KEY)).await;
    assert_ne!(reply.status, StatusCode::NOT_FOUND);
}

#[rstest]
#[case::keyed(mount)]
#[case::public(mount_public)]
#[tokio::test]
async fn the_mounts_keep_the_routes_they_are_given(
    #[case] mounted: fn(Router, &Arc<ServerState>) -> Router,
) {
    let given = Router::new().route("/registration-kept", get(|| async { "kept" }));
    let app = mounted(given, &server());
    let reply = call(app, "GET", "/registration-kept", None).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, b"kept");
}
