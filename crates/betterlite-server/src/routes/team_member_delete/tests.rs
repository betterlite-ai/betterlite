#![cfg(test)]

use std::sync::Arc;

use axum::body::{Bytes, to_bytes};
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_auth::user_roles::UserRole;

use crate::routes::tests::{empty_config, state_for};

use super::delete_member;
use super::engine::build;
use super::source_key_of;

#[tokio::test]
async fn missing_caller_is_unauthorized() {
    let state = state_for(&empty_config());
    let engine = Arc::new(build(&state));
    let response = Box::pin(delete_member(State(engine), None, None, Bytes::new())).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

// the dev-mode identity reaches the endpoint through the token the auth pipeline inserts
#[test]
fn dev_mode_token_is_the_source_key() {
    let token = constructed_identity(None, Some(UserRole::InternalUser), None).unwrap();
    let source_key = source_key_of(None, Some(Extension(token))).unwrap();
    assert!(
        source_key.0.is_some(),
        "the dev-mode token is handed to the endpoint"
    );
}

#[tokio::test]
async fn dev_mode_token_is_the_caller() {
    let state = state_for(&empty_config());
    let engine = Arc::new(build(&state));
    let token = constructed_identity(None, Some(UserRole::InternalUser), None).unwrap();
    let body = Bytes::from_static(br#"{"team_id":"team-1","user_id":"u1"}"#);
    let response = Box::pin(delete_member(
        State(engine),
        None,
        Some(Extension(token)),
        body,
    ))
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(
        text.contains("No db connected"),
        "the handler ran with the dev token and reached the missing-database answer, got {text}"
    );
}
