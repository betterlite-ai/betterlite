#![cfg(test)]

use crate::server::chat_setup::chat_executor;
use crate::server::inputs::StartupOutputs;
use crate::server::shared_state::{shared_for, shared_from_startup};
use crate::state::ServerState;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::router;

#[must_use]
pub(crate) fn empty_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("")
    .unwrap()
}

#[must_use]
pub(crate) fn state_for(config: &Config) -> Arc<ServerState> {
    state_over(config, None)
}

// a state whose Shared holds the database a test opened, so the audit rows and every shared store reach it
#[must_use]
pub(crate) fn state_over(config: &Config, db: Option<Arc<PostgresStore>>) -> Arc<ServerState> {
    let executor = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let shared = Arc::new(
        shared_for(
            config,
            Arc::clone(&executor.bundled_catalog),
            executor.client.clone(),
            BTreeMap::new(),
            db,
        )
        .unwrap(),
    );
    Arc::new(ServerState::new(config, Arc::new(executor), shared))
}

// a state over outputs a test filled first (its hooks, database or audit service), built as the server's start builds it
pub(crate) async fn state_from(config: &Config, startup: StartupOutputs) -> Arc<ServerState> {
    let executor = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let shared = shared_from_startup(config, &executor, startup, &TaskTracker::new(), false)
        .await
        .unwrap();
    Arc::new(ServerState::new(config, Arc::new(executor), shared))
}

#[tokio::test]
async fn stub_routes_answer_not_found() {
    let config = empty_config();
    let application = router(state_for(&config), Router::new(), Router::new());
    let health = application
        .clone()
        .oneshot(
            Request::get("/health/liveness")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let unserved = application
        .oneshot(
            Request::get("/v1/chat/completions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unserved.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(unserved.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*body, br#"{"detail":"Not Found"}"#);
}

#[rstest]
#[case::liveliness("/health/liveliness", r#""I'm alive!""#)]
#[case::liveness("/health/liveness", r#""I'm alive!""#)]
#[case::readiness("/health/readiness", r#"{"status":"healthy"}"#)]
#[tokio::test]
async fn health_area_answers_without_a_key(#[case] path: &str, #[case] expected: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-test-master\n")
    .unwrap();
    let application = router(state_for(&config), Router::new(), Router::new());
    let health = application
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let body = to_bytes(health.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*body, expected.as_bytes());
}

#[rstest]
#[case::liveliness("/health/liveliness", r#""I'm alive!""#)]
#[case::liveness("/health/liveness", r#""I'm alive!""#)]
#[case::readiness("/health/readiness", r#"{"status":"healthy"}"#)]
#[tokio::test]
async fn health_area_started_shutdown_answers_503(#[case] path: &str, #[case] healthy: &str) {
    let config = empty_config();
    let state = state_for(&config);
    let application = router(Arc::clone(&state), Router::new(), Router::new());
    let healthy_response = application
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(healthy_response.status(), StatusCode::OK);
    let healthy_body = to_bytes(healthy_response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&*healthy_body, healthy.as_bytes());
    state.shared.shutdown.start_shutdown();
    let health = application
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = to_bytes(health.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*body, br#"{"status":"shutting_down"}"#);
}

#[tokio::test]
async fn health_area_unknown_path_answers_not_found() {
    let config = empty_config();
    let application = router(state_for(&config), Router::new(), Router::new());
    let health = application
        .oneshot(
            Request::get("/health/unlisted")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(health.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*body, br#"{"detail":"Not Found"}"#);
}
