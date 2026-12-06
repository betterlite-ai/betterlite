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
    let reply = call(&state, get_request("/cloudzero/settings", None)).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    let reply = call(
        &state,
        put_request("/cloudzero/settings", None, r#"{"connection_id": "c"}"#),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    let reply = call(
        &state,
        post_request(
            "/cloudzero/init",
            None,
            r#"{"api_key": "k", "connection_id": "c"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    let reply = call(&state, post_request("/cloudzero/dry-run", None, "{}")).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    let reply = call(&state, post_request("/cloudzero/export", None, "{}")).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    let reply = call(&state, delete_request("/cloudzero/delete", None)).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_database_missing_answers_each_route() {
    let state = CloudZeroRoutesState { backend: None };
    let reply = call(
        &state,
        put_request(
            "/cloudzero/settings",
            Some(admin()),
            r#"{"connection_id": "c"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(reply.detail().starts_with("DB not connected."));
    let reply = call(&state, delete_request("/cloudzero/delete", Some(admin()))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(reply.detail().starts_with("DB not connected."));
    let reply = call(
        &state,
        post_request("/cloudzero/dry-run", Some(admin()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        reply
            .detail()
            .starts_with("Failed to perform CloudZero dry run export: DB not connected.")
    );
}
