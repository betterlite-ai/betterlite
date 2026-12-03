#![cfg(test)]

use std::time::Duration;

use axum::body::to_bytes;
use axum::http::{Method, StatusCode};
use rstest::rstest;
use tokio::time::{Instant, advance};

use super::{StaleOutcome, StaleSessions as _};
use crate::mcp::session_registry::IDLE_TIMEOUT;
use crate::mcp::session_registry::tests::{live, registration, registry};
use crate::mcp::session_registry::tracking::{RequestGuard, Tracking as _};

#[rstest]
#[case::boundary(1800)]
#[case::older(1801)]
#[tokio::test(start_paused = true)]
async fn admin_replays_renew_until_exact_timeout(#[case] age: u64) {
    let registry = registry();
    assert!(!registry.is_admin_terminated("test-unknown", Instant::now()));
    registry
        .state
        .lock()
        .unwrap()
        .admin
        .insert("test-id".to_owned(), Instant::now());
    advance(Duration::from_secs(1799)).await;
    assert!(registry.is_admin_terminated("test-id", Instant::now()));
    advance(Duration::from_secs(1799)).await;
    assert!(registry.is_admin_terminated("test-id", Instant::now()));
    advance(Duration::from_secs(age)).await;
    assert!(!registry.is_admin_terminated("test-id", Instant::now()));
    assert!(registry.state.lock().unwrap().admin.is_empty());
}

#[rstest]
#[case::boundary(1)]
#[case::older(2)]
#[tokio::test(start_paused = true)]
async fn forget_keeps_only_unexpired_marks(#[case] gap: u64) {
    let registry = registry();
    registry
        .state
        .lock()
        .unwrap()
        .admin
        .insert("test-old".to_owned(), Instant::now());
    advance(Duration::from_secs(gap)).await;
    registry
        .state
        .lock()
        .unwrap()
        .admin
        .insert("test-new".to_owned(), Instant::now());
    advance(Duration::from_secs(1799)).await;
    registry.forget_expired_admin_ids(Instant::now());
    let state = registry.state.lock().unwrap();
    assert!(!state.admin.contains_key("test-old"));
    assert!(state.admin.contains_key("test-new"));
    drop(state);
}

#[tokio::test(start_paused = true)]
async fn stale_routes_live_delete_admin_and_unknown() {
    let registry = registry();
    let id = live(&registry, "test-owner").await;
    registry
        .state
        .lock()
        .unwrap()
        .admin
        .insert(id.clone(), Instant::now());
    assert!(matches!(
        registry.check_stale(&id, &Method::DELETE),
        StaleOutcome::Continue
    ));
    assert!(matches!(
        registry.check_stale(&id, &Method::POST),
        StaleOutcome::Continue
    ));
    assert!(registry.transport.terminate(&id));
    let StaleOutcome::Done(deleted) = registry.check_stale(&id, &Method::DELETE) else {
        panic!("DELETE must finish");
    };
    assert_eq!(deleted.status(), StatusCode::OK);
    let body = to_bytes(deleted.into_body(), 1024).await.unwrap();
    assert_eq!(
        body.as_ref(),
        br#"{"message":"Session terminated successfully"}"#
    );
    assert!(registry.session_auth(&id).is_none());
}

#[tokio::test(start_paused = true)]
async fn admin_stale_returns_404_then_strips_after_expiry() {
    let registry = registry();
    let id = "test-terminated";
    registry
        .state
        .lock()
        .unwrap()
        .admin
        .insert(id.to_owned(), Instant::now());
    advance(Duration::from_secs(1799)).await;
    let StaleOutcome::Done(rejected) = registry.check_stale(id, &Method::POST) else {
        panic!("admin id must fail");
    };
    assert_eq!(rejected.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        rejected.headers().get("content-type").unwrap(),
        "application/json"
    );
    let error = to_bytes(rejected.into_body(), 1024).await.unwrap();
    assert_eq!(error.as_ref(), br#"{"error":"Not Found","details":"mcp-session-id was terminated by an administrator. Send initialize to start a new session."}"#);
    advance(IDLE_TIMEOUT).await;
    assert!(matches!(
        registry.check_stale(id, &Method::GET),
        StaleOutcome::StripHeader
    ));
    assert!(matches!(
        registry.check_stale("test-other", &Method::POST),
        StaleOutcome::StripHeader
    ));
}

#[tokio::test(start_paused = true)]
async fn unknown_delete_clears_tracking_and_never_renews_admin() {
    let registry = registry();
    let mut request = RequestGuard::default();
    registry.register("test-gone", registration("test-owner"), &mut request);
    registry
        .state
        .lock()
        .unwrap()
        .admin
        .insert("test-gone".to_owned(), Instant::now());
    let start = Instant::now();
    advance(Duration::from_secs(1)).await;
    assert!(matches!(
        registry.check_stale("test-gone", &Method::DELETE),
        StaleOutcome::Done(_)
    ));
    assert_eq!(
        registry.state.lock().unwrap().admin.get("test-gone"),
        Some(&start)
    );
    assert!(registry.owner_of("test-gone").is_none());
    registry.finish(request, true);
}
