#![cfg(test)]

use std::sync::Arc;

use axum::body::{Bytes, to_bytes};
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::team_member_resets::error::{
    ACCESS_DENIED, NO_DATABASE, ResetError, SELF_RESET,
};
use rstest::rstest;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::routes::tests::auth_state;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

use super::adapter::GatewaySpendReset;
use super::error::ResetRouteError;
use super::{BUDGET_PATH, SPEND_PATH, management_call, spend_target};

// FastAPI's HTTPException(detail={"error": ...}) as a case's expected value
#[derive(Serialize)]
struct ErrorDetail<'message> {
    error: &'message str,
}

#[test]
fn spend_target_decodes_a_number() {
    let body = Bytes::from_static(br#"{"reset_to": 2.5}"#);
    let target = spend_target(&body).expect("a number");
    assert_eq!(target.decimal(), Some("2.5".parse::<Decimal>().unwrap()));
}

#[test]
fn spend_target_rejects_a_boolean() {
    let body = Bytes::from_static(br#"{"reset_to": true}"#);
    drop(spend_target(&body).expect_err("a boolean is rejected"));
}

#[test]
fn management_call_carries_the_function_name() {
    let call = management_call("reset_team_member_spend_fn", None);
    assert_eq!(call.function_name, "reset_team_member_spend_fn");
    assert!(call.user_api_key_dict.is_none());
}

#[test]
fn the_reset_paths_are_litellms() {
    assert_eq!(SPEND_PATH, "/team/{team_id}/member/{user_id}/reset_spend");
    assert_eq!(BUDGET_PATH, "/team/{team_id}/member/{user_id}/reset_budget");
}

#[tokio::test]
async fn resets_route_evicts_through_the_slot_invalidation() {
    let state = auth_state(&shared_config());
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let shared = Slot::composed(&state.auth_key_lookup)
        .map(|composed| Arc::clone(&composed.invalidation))
        .expect("the installed slot hands out its writer");
    let resets = GatewaySpendReset::new(&state);
    let invalidation = resets
        .invalidation
        .as_ref()
        .expect("the route holds the shared writer");
    assert!(Arc::ptr_eq(invalidation, &shared));
}

#[rstest]
#[case::no_database(
    ResetError::NoDatabase,
    StatusCode::INTERNAL_SERVER_ERROR,
    serde_json::to_value(ErrorDetail { error: NO_DATABASE }).expect("the expected detail")
)]
#[case::access_denied(
    ResetError::AccessDenied,
    StatusCode::FORBIDDEN,
    serde_json::to_value(ACCESS_DENIED).expect("the expected detail")
)]
#[case::self_reset(
    ResetError::SelfReset,
    StatusCode::FORBIDDEN,
    serde_json::to_value(ErrorDetail { error: SELF_RESET }).expect("the expected detail")
)]
#[tokio::test]
async fn reset_errors_render_fastapis_envelopes(
    #[case] error: ResetError,
    #[case] status: StatusCode,
    #[case] expected: JsonValue,
) {
    let response = ResetRouteError::Reset(error).into_response();
    assert_eq!(response.status(), status);
    let rendered = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let detail: JsonValue = serde_json::from_slice(rendered.as_ref()).unwrap();
    assert_eq!(detail["detail"], expected);
}

#[rstest]
#[case::missing(Bytes::from_static(b"{}"), "missing")]
#[case::boolean(Bytes::from_static(br#"{"reset_to": true}"#), "value_error")]
#[case::object(Bytes::from_static(br#"{"reset_to": {}}"#), "float_parsing")]
#[tokio::test]
async fn a_bad_body_renders_fastapis_issue(#[case] body: Bytes, #[case] issue_type: &str) {
    let error = spend_target(&body).expect_err("a bad body");
    let response = ResetRouteError::Reset(error).into_response();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let rendered = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let detail: JsonValue = serde_json::from_slice(rendered.as_ref()).unwrap();
    assert_eq!(detail["detail"][0]["type"], issue_type);
}
