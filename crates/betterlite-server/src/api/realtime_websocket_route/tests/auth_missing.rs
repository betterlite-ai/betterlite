use axum::body::Body;
use axum::http::{Request, StatusCode};

use super::support::{Setup, harness};

// a handshake the key layer did not authenticate is a bare 403, and the upgrade port never runs
#[tokio::test]
async fn auth_missing_answers_a_bare_403() {
    let route = harness(Setup::default());
    let request = Request::builder()
        .uri("/v1/realtime?model=realtime-a")
        .body(Body::empty())
        .unwrap();
    assert_eq!(route.send(request).await, StatusCode::FORBIDDEN);
    assert!(route.entries().is_empty());
}
