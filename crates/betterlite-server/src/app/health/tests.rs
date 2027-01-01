#![cfg(test)]

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use rstest::rstest;
use tower::ServiceExt as _;

use super::mount_public;
use crate::routes::tests::{empty_config, state_for};

#[rstest]
#[case::liveliness("/health/liveliness")]
#[case::liveness("/health/liveness")]
#[tokio::test]
async fn public_liveness_tracks_shutdown(#[case] path: &str) {
    let state = state_for(&empty_config());
    let router = mount_public(axum::Router::new(), &state);
    let live = router
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(live.status(), StatusCode::OK);
    let body = to_bytes(live.into_body(), 256_usize).await.unwrap();
    assert_eq!(&*body, br#""I'm alive!""#);
    state.shared.shutdown.start_shutdown();
    let draining = router
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(draining.status(), StatusCode::SERVICE_UNAVAILABLE);
    let shutdown = to_bytes(draining.into_body(), 256_usize).await.unwrap();
    assert_eq!(&*shutdown, br#"{"status":"shutting_down"}"#);
}
