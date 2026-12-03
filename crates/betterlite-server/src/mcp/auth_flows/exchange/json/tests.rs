#![cfg(test)]

use axum::http::StatusCode;
use betterlite_mcp::oauth_identity_binding::{BindingDenied, RejectionCode};
use betterlite_mcp::oauth_state::token_rules::TokenValidationFailure;
use betterlite_models::decisions::Json;

use super::{binding_rejection, stored_value, validation_rejection};
use crate::mcp::auth_flows::tests::testing::field;
use crate::mcp::dcr_flows::tests::testing::{blob, json};

#[test]
fn stored_value_mirrors_nested_json() {
    let text = r#"{"a":[1,true,null,"x"],"b":{"c":2.5}}"#;
    assert_eq!(stored_value(&json(text)), blob(text));
}

#[test]
fn stored_value_keeps_a_top_level_scalar() {
    assert_eq!(stored_value(&json("\"text\"")), blob("\"text\""));
    assert_eq!(stored_value(&json("false")), blob("false"));
    assert_eq!(stored_value(&json("null")), blob("null"));
}

#[test]
fn validation_rejection_names_the_field() {
    let error = validation_rejection(TokenValidationFailure {
        server_id: "server-1".to_owned(),
        field: "audience".to_owned(),
        message: "OAuth token rejected".to_owned(),
    });
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(
        field(&error.detail, "error"),
        Json::Text("token_validation_failed".to_owned())
    );
    assert_eq!(
        field(&error.detail, "server_id"),
        Json::Text("server-1".to_owned())
    );
    assert_eq!(
        field(&error.detail, "field"),
        Json::Text("audience".to_owned())
    );
    assert_eq!(
        field(&error.detail, "message"),
        Json::Text("OAuth token rejected".to_owned())
    );
}

#[test]
fn binding_rejection_carries_the_five_keys() {
    let error = binding_rejection(BindingDenied {
        code: RejectionCode::BindingFailed,
        description: "the token proves no identity".to_owned(),
        server_id: "server-1".to_owned(),
    });
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(
        field(&error.detail, "error"),
        Json::Text("oauth_identity_binding_failed".to_owned())
    );
    assert_eq!(
        field(&error.detail, "error_description"),
        Json::Text("the token proves no identity".to_owned())
    );
    assert_eq!(
        field(&error.detail, "server_id"),
        Json::Text("server-1".to_owned())
    );
    assert_eq!(
        field(&error.detail, "credential_owner"),
        Json::Text("caller".to_owned())
    );
    assert_eq!(field(&error.detail, "credential_stored"), Json::Bool(false));
}
