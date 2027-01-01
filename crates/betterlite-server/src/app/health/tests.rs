#![cfg(test)]

use std::pin::pin;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use tokio::time::{advance, pause, timeout};
use tower::ServiceExt as _;

use super::{mount, mount_public};
use crate::routes::tests::{CatalogDatabase, empty_config, state_for};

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

#[tokio::test]
async fn mounted_history_times_out_while_the_database_query_waits_for_a_lock() {
    let database = CatalogDatabase::open(2).await;
    let lock = database.pool.session().await.unwrap();
    lock.batch_execute(r#"BEGIN; LOCK TABLE "LiteLLM_HealthCheckTable" IN ACCESS EXCLUSIVE MODE"#)
        .await
        .unwrap();
    let state = database.state(&empty_config());
    let app = mount(axum::Router::new(), &state);
    let mut request = Request::get("/health/history").body(Body::empty()).unwrap();
    request.extensions_mut().insert(master_caller());
    let mut response = pin!(app.oneshot(request));
    assert!(
        timeout(Duration::from_millis(100), &mut response)
            .await
            .is_err()
    );
    pause();
    advance(Duration::from_secs(30)).await;
    let answer = timeout(Duration::from_secs(1), &mut response)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.status(), StatusCode::REQUEST_TIMEOUT);
    let body = to_bytes(answer.into_body(), 8192_usize).await.unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("request timed out")
    );
    tokio::time::resume();
    lock.batch_execute("ROLLBACK").await.unwrap();
    drop(lock);
    drop(state);
    database.close().await;
}
