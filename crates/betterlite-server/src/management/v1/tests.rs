#![cfg(test)]

use crate::routes::{
    router,
    tests::{empty_config, state_for},
};
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use rstest::rstest;
use std::sync::{Arc, atomic::AtomicBool};
use tower::ServiceExt as _;

#[rstest]
#[case::budgets(Method::GET, "/management/v1/budgets")]
#[case::end_users(Method::GET, "/management/v1/spend_logs/end_users")]
#[case::users(Method::GET, "/management/v1/spend_logs/users")]
#[case::bulk_users(Method::POST, "/management/v1/users/bulk")]
#[case::delete_users(Method::POST, "/management/v1/users/bulk_delete")]
#[case::delete_members(Method::POST, "/management/v1/teams/team/members/bulk_delete")]
#[case::update_members(Method::POST, "/management/v1/teams/team/members/bulk_update")]
#[tokio::test]
async fn seven_paths_are_mounted_once(#[case] method: Method, #[case] path: &str) {
    let app = router(
        state_for(&empty_config()),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method.clone())
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND, "{path}");
    assert_ne!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
    let short = path.strip_prefix("/management/v1").unwrap();
    let absent = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(short)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(absent.status(), StatusCode::NOT_FOUND, "{short}");
}
