#![cfg(test)]

use axum::http::StatusCode;

use super::support::{
    FakeCloudZero, admin, call, delete_request, get_request, post_request, put_request,
    stored_settings,
};
use crate::finops::cloudzero_routes::state::CloudZeroRoutesState;

#[tokio::test]
async fn auth_every_route_rejects_a_missing_caller() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let state = fake.state();
    let get_reply = call(&state, get_request("/cloudzero/settings", None)).await;
    assert_eq!(get_reply.status, StatusCode::UNAUTHORIZED);
    let put_reply = call(
        &state,
        put_request("/cloudzero/settings", None, r#"{"connection_id": "c"}"#),
    )
    .await;
    assert_eq!(put_reply.status, StatusCode::UNAUTHORIZED);
    let init_reply = call(
        &state,
        post_request(
            "/cloudzero/init",
            None,
            r#"{"api_key": "k", "connection_id": "c"}"#,
        ),
    )
    .await;
    assert_eq!(init_reply.status, StatusCode::UNAUTHORIZED);
    let dry_run_reply = call(&state, post_request("/cloudzero/dry-run", None, "{}")).await;
    assert_eq!(dry_run_reply.status, StatusCode::UNAUTHORIZED);
    let export_reply = call(&state, post_request("/cloudzero/export", None, "{}")).await;
    assert_eq!(export_reply.status, StatusCode::UNAUTHORIZED);
    let delete_reply = call(&state, delete_request("/cloudzero/delete", None)).await;
    assert_eq!(delete_reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_database_missing_answers_each_route() {
    let state = CloudZeroRoutesState { backend: None };
    let put_reply = call(
        &state,
        put_request(
            "/cloudzero/settings",
            Some(admin()),
            r#"{"connection_id": "c"}"#,
        ),
    )
    .await;
    assert_eq!(put_reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(put_reply.detail().starts_with("DB not connected."));
    let delete_reply = call(&state, delete_request("/cloudzero/delete", Some(admin()))).await;
    assert_eq!(delete_reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(delete_reply.detail().starts_with("DB not connected."));
    let dry_run_reply = call(
        &state,
        post_request("/cloudzero/dry-run", Some(admin()), "{}"),
    )
    .await;
    assert_eq!(dry_run_reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        dry_run_reply
            .detail()
            .starts_with("Failed to perform CloudZero dry run export: DB not connected.")
    );
}
