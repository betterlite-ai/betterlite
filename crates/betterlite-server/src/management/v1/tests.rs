#![cfg(test)]

use crate::auth::route_match::admit;
use crate::routes::{
    router,
    tests::{empty_config, state_for},
};
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use rstest::rstest;
use secrecy::SecretString;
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
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("master"));
    let app = router(
        state_for(&config),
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
                .header("authorization", "Bearer master")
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
                .header("authorization", "Bearer master")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(absent.status(), StatusCode::NOT_FOUND, "{short}");
}

#[rstest]
#[case::delete("/management/v1/teams/team/members/bulk_delete", true)]
#[case::update("/management/v1/teams/team/members/bulk_update", true)]
#[case::unknown_action("/management/v1/teams/team/members/unknown", false)]
#[case::empty_team("/management/v1/teams//members/bulk_update", false)]
fn admission_uses_shared_routes(#[case] path: &str, #[case] accepted: bool) {
    assert_eq!(admit(path, "POST").is_ok(), accepted);
}
