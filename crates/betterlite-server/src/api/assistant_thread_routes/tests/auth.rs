#![allow(
    clippy::too_many_lines,
    reason = "the one test walks every alias to prove the auth gate covers all eight"
)]

use std::sync::atomic::AtomicBool;

use axum::Router;

use super::*;

#[tokio::test]
async fn thread_routes_require_auth() {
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
    let aliases = [
        ("POST", "/v1/threads"),
        ("POST", "/threads"),
        ("GET", "/v1/threads/thread_a"),
        ("GET", "/threads/thread_a"),
        ("POST", "/v1/threads/thread_a/messages"),
        ("POST", "/threads/thread_a/messages"),
        ("GET", "/v1/threads/thread_a/messages"),
        ("GET", "/threads/thread_a/messages"),
    ];
    for (method, path) in aliases {
        let body = if method == "POST" {
            String::from("{}")
        } else {
            String::new()
        };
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
}
