#![cfg(test)]

use axum::http::StatusCode;
use betterlite_mcp::oauth_identity_binding::{BindingDenied, RejectionCode};
use betterlite_mcp::oauth_state::token_rules::TokenValidationFailure;
use betterlite_models::decisions::Json;

use super::{
    ExpiresIn, TextValue, TokenFields, TokenResponse, TokenText, binding_rejection, stored_value,
    validation_rejection,
};
use crate::mcp::auth_flows::tests::testing::field;
use crate::mcp::dcr_flows::tests::testing::{blob, json};

fn body(raw: &str) -> TokenResponse {
    serde_json::from_str(raw).expect("the body is a token response")
}

fn fields(raw: &str) -> TokenFields {
    match body(raw) {
        TokenResponse::Fields(fields) => *fields,
        TokenResponse::Other(_) => panic!("the body is a JSON object"),
    }
}

fn seconds(raw: &str) -> Option<i64> {
    fields(raw).expires_in.as_ref().and_then(ExpiresIn::seconds)
}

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
fn a_token_object_keeps_the_modeled_and_provider_fields() {
    let raw = r#"{"access_token":"a","token_type":"Bearer","expires_in":3600,"refresh_token":"r","scope":"read","audience":"api"}"#;
    assert_eq!(body(raw).to_json(), json(raw));
}

#[test]
fn a_non_object_body_has_no_token_fields() {
    let response = body("[1,2]");
    assert!(response.fields().is_none());
    assert_eq!(response.to_json(), Json::Null);
    assert_eq!(response.validation_value(), blob("null"));
}

#[test]
fn an_object_body_is_a_token_body() {
    let response = body("{}");
    assert!(response.fields().is_some());
}

#[test]
fn the_validation_value_is_the_wire_object() {
    let response = body(r#"{"access_token":"a","audience":"api"}"#);
    assert_eq!(
        response.validation_value(),
        blob(r#"{"access_token":"a","audience":"api"}"#)
    );
}

#[test]
fn json_fields_keep_the_provider_keys() {
    let fields = fields(r#"{"access_token":"a","audience":"api"}"#);
    assert_eq!(
        fields.json_fields().get("access_token"),
        Some(&blob("\"a\""))
    );
    assert_eq!(fields.json_fields().get("audience"), Some(&blob("\"api\"")));
}

#[test]
fn expires_in_echoes_the_type_it_arrived_with() {
    assert_eq!(
        field(
            &body(r#"{"access_token":"a","expires_in":5}"#).to_json(),
            "expires_in"
        ),
        json("5")
    );
    assert_eq!(
        field(
            &body(r#"{"access_token":"a","expires_in":"5"}"#).to_json(),
            "expires_in"
        ),
        Json::Text("5".to_owned())
    );
    assert_eq!(
        field(
            &body(r#"{"access_token":"a","expires_in":true}"#).to_json(),
            "expires_in"
        ),
        Json::Bool(true)
    );
    assert_eq!(
        field(
            &body(r#"{"access_token":"a","expires_in":{"seconds":5}}"#).to_json(),
            "expires_in"
        ),
        Json::Null
    );
}

#[test]
fn expires_in_seconds_reads_an_integer_or_a_numeric_text() {
    assert_eq!(seconds(r#"{"access_token":"a","expires_in":5}"#), Some(5));
    assert_eq!(
        seconds(r#"{"access_token":"a","expires_in":" 7 "}"#),
        Some(7)
    );
    assert_eq!(seconds(r#"{"access_token":"a","expires_in":1.5}"#), None);
    assert_eq!(seconds(r#"{"access_token":"a","expires_in":true}"#), None);
    assert_eq!(seconds(r#"{"access_token":"a"}"#), None);
}

#[test]
fn a_wrong_typed_boundary_value_is_not_a_token_text() {
    let fields = fields(r#"{"access_token":42,"refresh_token":43,"scope":44,"token_type":45}"#);
    assert!(
        fields
            .access_token
            .as_ref()
            .and_then(TokenText::secret_non_empty)
            .is_none()
    );
    assert!(
        fields
            .refresh_token
            .as_ref()
            .and_then(TokenText::secret_non_empty)
            .is_none()
    );
    assert!(
        fields
            .scope
            .as_ref()
            .and_then(TextValue::text_non_empty)
            .is_none()
    );
    assert!(
        fields
            .token_type
            .as_ref()
            .and_then(TextValue::text_non_empty)
            .is_none()
    );
    assert!(fields.json_fields().is_empty());
}

#[test]
fn an_empty_text_is_not_a_usable_token_or_scope() {
    let fields = fields(r#"{"access_token":"","refresh_token":"","scope":"","token_type":""}"#);
    assert!(
        fields
            .access_token
            .as_ref()
            .and_then(TokenText::secret_non_empty)
            .is_none()
    );
    assert!(
        fields
            .refresh_token
            .as_ref()
            .and_then(TokenText::secret_non_empty)
            .is_none()
    );
    assert!(
        fields
            .scope
            .as_ref()
            .and_then(TextValue::text_non_empty)
            .is_none()
    );
    assert_eq!(
        fields
            .token_type
            .as_ref()
            .and_then(TextValue::text_non_empty),
        Some("")
    );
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
