#![allow(
    clippy::shadow_unrelated,
    clippy::too_many_lines,
    reason = "the one test walks every alias to prove the auth gate covers all eight, and rebinds its request and response per alias"
)]

use std::sync::atomic::AtomicBool;

use axum::Router;
use rstest::rstest;

use super::*;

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
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: secret-master-key\n")
    .expect("the auth configuration loads");
    let server = crate::routes::tests::state_for(&config);
    let application = crate::routes::router(
        server,
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::empty())
        .expect("the request builds");
    let response = application
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    let answer = String::from_utf8(bytes.to_vec()).expect("the body is UTF-8");
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "{method} {path}: {answer}"
    );
    let parsed = json_value(&answer);
    assert_eq!(parsed["error"]["type"], "authentication_error", "{answer}");
    assert_eq!(parsed["error"]["param"], Value::Null, "{answer}");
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
    let response = application
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");
    assert_ne!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "a valid key authenticates {method} {path}"
    );
}
