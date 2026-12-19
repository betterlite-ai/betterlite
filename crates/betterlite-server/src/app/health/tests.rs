use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt as _;

use super::mount_public;
use crate::routes::tests::{empty_config, state_for};

#[tokio::test]
async fn public_liveness_aliases_answer_without_a_key_and_follow_shutdown() {
    let state = state_for(&empty_config());
    let router = mount_public(axum::Router::new(), &state);
    for path in ["/health/liveliness", "/health/liveness"] {
        let response = router
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    state.shared.shutdown.start_shutdown();
    for path in ["/health/liveliness", "/health/liveness"] {
        let response = router
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
