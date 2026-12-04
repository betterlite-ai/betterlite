#![cfg(test)]

use axum::http::StatusCode;
use betterlite_db::mcp_stored_contracts::{JsonValue, MAX_STORED_BYTES};
use betterlite_mcp::oauth_identity_binding::{BindingDenied, RejectionCode};
use betterlite_mcp::oauth_state::token_rules::TokenValidationFailure;
use betterlite_models::decisions::Json;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde_json::Number;

use super::{
    ExpiresIn, ProviderFields, TextValue, TokenFields, TokenText, UpstreamToken, binding_rejection,
    validation_rejection,
};
use crate::mcp::auth_flows::tests::testing::field;

fn body(raw: &str) -> UpstreamToken {
    UpstreamToken::parse(raw).expect("the body is JSON")
}

fn fields(raw: &str) -> TokenFields {
    body(raw).fields.expect("the body is a JSON object")
}

fn seconds(raw: &str) -> Option<i64> {
    fields(raw).expires_in.as_ref().and_then(ExpiresIn::seconds)
}

#[test]
fn a_non_object_body_has_no_token_fields() {
    let response = body("[1,2]");
    assert!(response.fields.is_none());
    assert!(response.provider_fields.is_empty());
    let input = response.validation_input();
    assert!(input.access_token.is_none());
    assert!(input.refresh_token.is_none());
    assert!(input.id_token.is_none());
    assert!(input.extensions.is_empty());
}

#[test]
fn a_positional_array_is_not_a_token_body() {
    let response = body(r#"["a","Bearer","60","r","read"]"#);
    assert!(response.fields.is_none());
}

#[test]
fn an_object_body_is_a_token_body() {
    let response = body("{}");
    assert!(response.fields.is_some());
}

#[test]
fn the_validation_input_keeps_typed_tokens_and_provider_keys() {
    let response =
        body(r#"{"access_token":"secret","refresh_token":"r","id_token":"jwt","audience":"api"}"#);
    assert_eq!(
        response
            .validation_input()
            .access_token
            .map(|text| text.expose_secret()),
        Some("secret")
    );
    assert_eq!(
        response
            .validation_input()
            .refresh_token
            .map(|text| text.expose_secret()),
        Some("r")
    );
    assert_eq!(
        response
            .validation_input()
            .id_token
            .map(|text| text.expose_secret()),
        Some("jwt")
    );
    assert_eq!(
        response.validation_input().extensions.get("audience"),
        Some(&JsonValue::String("api".to_owned()))
    );
    assert_eq!(
        response.provider_fields.get("audience"),
        Some(&JsonValue::String("api".to_owned()))
    );
    assert!(
        response
            .validation_input()
            .extensions
            .get("access_token")
            .is_none()
    );
}

#[test]
fn the_validation_input_carries_the_modeled_non_secret_fields() {
    let response = body(r#"{"access_token":"a","token_type":"Bearer","scope":"read"}"#);
    let input = response.validation_input();
    assert_eq!(input.token_type, Some("Bearer"));
    assert_eq!(input.scope, Some("read"));
    assert!(input.access_token.is_some());
    assert!(input.extensions.is_empty());
}

#[test]
fn the_validation_input_carries_expires_in() {
    let response = body(r#"{"access_token":"a","expires_in":300}"#);
    assert!(matches!(
        response.validation_input().expires_in,
        Some(TokenValidationValue::Number(number)) if number.as_i64() == Some(300)
    ));
}

#[test]
fn a_non_object_provider_body_names_the_expected_shape() {
    let Err(error) = serde_json::from_str::<ProviderFields>("[1]") else {
        panic!("an array is not a token endpoint object");
    };
    assert!(
        error
            .to_string()
            .contains("expected the token endpoint's JSON object"),
        "the visitor names what it reads: {error}"
    );
}

#[test]
fn a_provider_number_stays_a_json_number_in_extensions() {
    let response = body(r#"{"access_token":"a","ratio":0.5}"#);
    let ratio = Number::from_f64(0.5).expect("0.5 is a JSON number");
    assert_eq!(
        response.validation_input().extensions.get("ratio"),
        Some(&JsonValue::Number(ratio))
    );
}

#[test]
fn a_modeled_key_never_reaches_the_provider_fields() {
    let response = body(r#"{"access_token":{"token":"secret"},"audience":"api"}"#);
    assert_eq!(
        response.validation_input().extensions.get("audience"),
        Some(&JsonValue::String("api".to_owned()))
    );
    assert!(response.validation_input().access_token.is_none());
    assert_eq!(response.validation_input().extensions.len(), 1);
}

#[test]
fn the_binding_input_carries_the_id_token_as_a_secret() {
    let token = fields(r#"{"access_token":"a","refresh_token":"r","id_token":"jwt"}"#);
    let input = token
        .id_token
        .as_ref()
        .and_then(TokenText::secret_non_empty)
        .expect("non-empty id_token is bound");
    assert_eq!(input.expose_secret(), "jwt");
    assert!(token.access_token.is_some());
    assert!(token.refresh_token.is_some());
}

#[rstest]
#[case::absent(r#"{}"#)]
#[case::empty(r#"{"id_token":""}"#)]
#[case::null(r#"{"id_token":null}"#)]
#[case::wrong_type(r#"{"id_token":42}"#)]
fn the_binding_input_omits_absent_empty_or_non_string_id_tokens(#[case] raw: &str) {
    assert!(
        fields(raw)
            .id_token
            .as_ref()
            .and_then(TokenText::secret_non_empty)
            .is_none()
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
    let token = fields(r#"{"access_token":42,"refresh_token":43,"scope":44,"token_type":45}"#);
    assert!(
        token
            .access_token
            .as_ref()
            .and_then(TokenText::secret_non_empty)
            .is_none()
    );
    assert!(
        token
            .refresh_token
            .as_ref()
            .and_then(TokenText::secret_non_empty)
            .is_none()
    );
    assert!(
        token
            .scope
            .as_ref()
            .and_then(TextValue::text_non_empty)
            .is_none()
    );
    assert!(
        token
            .token_type
            .as_ref()
            .and_then(TextValue::text_non_empty)
            .is_none()
    );
}

#[test]
fn an_empty_text_is_not_a_usable_token_or_scope() {
    let token = fields(r#"{"access_token":"","refresh_token":"","scope":"","token_type":""}"#);
    assert!(
        token
            .access_token
            .as_ref()
            .and_then(TokenText::secret_non_empty)
            .is_none()
    );
    assert!(
        token
            .refresh_token
            .as_ref()
            .and_then(TokenText::secret_non_empty)
            .is_none()
    );
    assert!(
        token
            .scope
            .as_ref()
            .and_then(TextValue::text_non_empty)
            .is_none()
    );
    assert_eq!(
        token
            .token_type
            .as_ref()
            .and_then(TextValue::text_non_empty),
        Some("")
    );
}

#[test]
fn the_body_depth_stops_at_the_stored_limit() {
    let at_limit = format!("{}{}", "[".repeat(64), "]".repeat(64));
    let parsed = UpstreamToken::parse(&at_limit).expect("64 nested arrays are within the limit");
    assert!(parsed.fields.is_none());
    let over_limit = format!("{}{}", "[".repeat(65), "]".repeat(65));
    assert!(
        UpstreamToken::parse(&over_limit).is_err(),
        "65 nested arrays exceed the stored depth limit"
    );
}

#[test]
fn a_provider_value_stops_at_the_stored_depth_limit() {
    let at_limit = format!(
        r#"{{"access_token":"a","audience":{}{}}}"#,
        "[".repeat(64),
        "]".repeat(64)
    );
    UpstreamToken::parse(&at_limit).expect("64 nested provider arrays are within the limit");
    let over_limit = format!(
        r#"{{"access_token":"a","audience":{}{}}}"#,
        "[".repeat(65),
        "]".repeat(65)
    );
    assert!(
        UpstreamToken::parse(&over_limit).is_err(),
        "65 nested provider arrays exceed the stored depth limit"
    );
}

#[test]
fn a_body_at_the_stored_size_limit_parses() {
    let at_limit = format!(
        r#"{{"access_token":"{}"}}"#,
        "a".repeat(MAX_STORED_BYTES - 19)
    );
    assert_eq!(at_limit.len(), MAX_STORED_BYTES);
    UpstreamToken::parse(&at_limit).expect("a body at the size limit parses");
}

#[test]
fn a_body_over_the_stored_size_limit_does_not_parse() {
    let padded = format!(r#"{{"access_token":"{}"}}"#, "a".repeat(0x0010_0000));
    assert!(
        UpstreamToken::parse(&padded).is_err(),
        "a body over 1 MiB exceeds the stored size limit"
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
