#![allow(
    clippy::shadow_unrelated,
    clippy::too_many_lines,
    reason = "the one test walks every alias to prove the auth gate covers all eight, and rebinds its request and response per alias"
)]

use std::sync::atomic::AtomicBool;

use axum::Router;
use rstest::rstest;

use super::*;
use crate::routes::router;

fn master_key_application() -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: secret-master-key\n")
    .expect("the auth configuration loads");
    let server = state_for(&config);
    router(
        server,
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    )
}

async fn call_router(application: Router, request: Request<Body>) -> (StatusCode, String) {
    let response = application
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    (
        status,
        String::from_utf8(bytes.to_vec()).expect("the body is UTF-8"),
    )
}

#[rstest]
#[case::create_v1("POST", "/v1/threads")]
#[case::create_root("POST", "/threads")]
#[case::get_v1("GET", "/v1/threads/thread_a")]
#[case::get_root("GET", "/threads/thread_a")]
#[case::add_v1("POST", "/v1/threads/thread_a/messages")]
#[case::add_root("POST", "/threads/thread_a/messages")]
#[case::list_v1("GET", "/v1/threads/thread_a/messages")]
#[case::list_root("GET", "/threads/thread_a/messages")]
#[tokio::test]
async fn thread_routes_require_auth(#[case] method: &str, #[case] path: &str) {
    let application = master_key_application();
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::empty())
        .expect("the request builds");
    let (status, answer) = call_router(application.clone(), request).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "{method} {path}: {answer}"
    );
    let parsed = json_value(&answer);
    assert_eq!(parsed["error"]["type"], "auth_error", "{answer}");
    assert_eq!(parsed["error"]["param"], "None", "{answer}");
    assert_eq!(parsed["error"]["code"], "401", "{answer}");

    let body = if method == "POST" {
        String::from("{}")
    } else {
        String::new()
    };
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {MASTER_KEY}"))
        .body(Body::from(body))
        .expect("the request builds");
    let (status, _) = call_router(application, request).await;
    assert_ne!(
        status,
        StatusCode::UNAUTHORIZED,
        "a valid key authenticates {method} {path}"
    );
}

// LiteLLM's auth-time reader accepts a scalar as request_data and later answers 500; betterlite rejects it with the 400 the body earns.
#[tokio::test]
async fn scalar_create_thread_body_is_refused_before_the_handler() {
    let request = Request::builder()
        .method("POST")
        .uri("/v1/threads")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {MASTER_KEY}"))
        .body(Body::from(String::from("42")))
        .expect("the request builds");
    let (status, answer) = call_router(master_key_application(), request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    let parsed = json_value(&answer);
    assert_eq!(parsed["error"]["type"], "invalid_request_error", "{answer}");
    assert_eq!(parsed["error"]["param"], "request_body", "{answer}");
    assert_eq!(parsed["error"]["code"], "400", "{answer}");
}
