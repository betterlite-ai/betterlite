#![cfg(test)]

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;

use crate::routes::tests::{empty_config, state_for};

use super::delete_member;
use super::engine::build;

#[tokio::test]
async fn missing_caller_is_unauthorized() {
    let state = state_for(&empty_config());
    let engine = Arc::new(build(&state));
    let response = Box::pin(delete_member(State(engine), None, Bytes::new())).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
