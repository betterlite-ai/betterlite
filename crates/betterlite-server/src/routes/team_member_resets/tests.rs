#![cfg(test)]

use axum::body::{Bytes, to_bytes};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::team_member_resets::error::{
    ACCESS_DENIED, NO_DATABASE, ResetError, SELF_RESET,
};
use rust_decimal::Decimal;

use super::error::ResetRouteError;
use super::{BUDGET_PATH, SPEND_PATH, management_call, spend_target};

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
async fn reset_errors_render_fastapis_envelopes() {
    let cases = [
        (
            ResetError::NoDatabase,
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({"error": NO_DATABASE}),
        ),
        (
            ResetError::AccessDenied,
            StatusCode::FORBIDDEN,
            serde_json::json!(ACCESS_DENIED),
        ),
        (
            ResetError::SelfReset,
            StatusCode::FORBIDDEN,
            serde_json::json!({"error": SELF_RESET}),
        ),
    ];
    for (error, status, expected) in cases {
        let response = ResetRouteError::Reset(error).into_response();
        assert_eq!(response.status(), status);
        let rendered = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let detail: JsonValue = serde_json::from_slice(rendered.as_ref()).unwrap();
        assert_eq!(detail, serde_json::json!({"detail": expected}));
    }
}

#[tokio::test]
async fn a_bad_body_renders_fastapis_issue() {
    let cases = [
        (Bytes::from_static(br#"{}"#), "missing"),
        (Bytes::from_static(br#"{"reset_to": true}"#), "value_error"),
        (Bytes::from_static(br#"{"reset_to": {}}"#), "float_parsing"),
    ];
    for (body, issue_type) in cases {
        let error = spend_target(&body).expect_err("a bad body");
        let response = ResetRouteError::Reset(error).into_response();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let rendered = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let detail: JsonValue = serde_json::from_slice(rendered.as_ref()).unwrap();
        assert_eq!(detail["detail"][0]["type"], issue_type);
    }
}
