#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_db::mcp_stored_contracts::JsonValue;

use super::{
    TokenValidationFailure, TokenValidationInput, TokenValidationValue,
    validate_token_response as validate_typed_token_response,
};
use secrecy::SecretString;

fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

fn rules(text: &str) -> BTreeMap<String, JsonValue> {
    serde_json::from_str(text).unwrap()
}

struct TokenResponseFixture {
    access_token: Option<SecretString>,
    refresh_token: Option<SecretString>,
    id_token: Option<SecretString>,
    token_type: Option<String>,
    scope: Option<String>,
    expires_in: Option<FixtureValue>,
    extensions: BTreeMap<String, JsonValue>,
}

enum FixtureValue {
    Text(String),
    Number(serde_json::Number),
    Bool(bool),
}

impl TokenResponseFixture {
    fn from_json(response: &JsonValue) -> Self {
        let JsonValue::Object(fields) = response else {
            return Self {
                access_token: None,
                refresh_token: None,
                id_token: None,
                token_type: None,
                scope: None,
                expires_in: None,
                extensions: BTreeMap::new(),
            };
        };
        let mut extensions = fields.clone();
        let access_token = take_secret(&mut extensions, "access_token");
        let refresh_token = take_secret(&mut extensions, "refresh_token");
        let id_token = take_secret(&mut extensions, "id_token");
        let token_type = take_text(&mut extensions, "token_type");
        let scope = take_text(&mut extensions, "scope");
        let expires_in = match extensions.remove("expires_in") {
            Some(JsonValue::Bool(flag)) => Some(FixtureValue::Bool(flag)),
            Some(JsonValue::Number(number)) => Some(FixtureValue::Number(number)),
            Some(JsonValue::String(text)) => Some(FixtureValue::Text(text)),
            Some(JsonValue::Null | JsonValue::Array(_) | JsonValue::Object(_)) | None => None,
        };
        Self {
            access_token,
            refresh_token,
            id_token,
            token_type,
            scope,
            expires_in,
            extensions,
        }
    }

    fn view(&self) -> TokenValidationInput<'_> {
        TokenValidationInput {
            access_token: self.access_token.as_ref(),
            refresh_token: self.refresh_token.as_ref(),
            id_token: self.id_token.as_ref(),
            token_type: self.token_type.as_deref(),
            scope: self.scope.as_deref(),
            expires_in: self.expires_in.as_ref().map(|value| match value {
                FixtureValue::Text(text) => TokenValidationValue::Text(text),
                FixtureValue::Number(number) => TokenValidationValue::Number(number),
                FixtureValue::Bool(flag) => TokenValidationValue::Bool(*flag),
            }),
            extensions: &self.extensions,
        }
    }
}

fn take_secret(fields: &mut BTreeMap<String, JsonValue>, key: &str) -> Option<SecretString> {
    match fields.remove(key) {
        Some(JsonValue::String(text)) => Some(SecretString::from(text)),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        )
        | None => None,
    }
}

fn take_text(fields: &mut BTreeMap<String, JsonValue>, key: &str) -> Option<String> {
    match fields.remove(key) {
        Some(JsonValue::String(text)) => Some(text),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        )
        | None => None,
    }
}

fn validate_token_response(
    response: &JsonValue,
    token_rules: &BTreeMap<String, JsonValue>,
    server_id: &str,
) -> Result<(), TokenValidationFailure> {
    let response = TokenResponseFixture::from_json(response);
    validate_typed_token_response(&response.view(), token_rules, server_id)
}

fn expected_failure(field: &str, message: &str) -> TokenValidationFailure {
    TokenValidationFailure {
        server_id: "srv".to_owned(),
        field: field.to_owned(),
        message: message.to_owned(),
    }
}

#[test]
fn accepts_an_empty_rule_map() {
    assert_eq!(
        validate_token_response(
            &json(r#"{"access_token":"token"}"#),
            &BTreeMap::new(),
            "srv"
        ),
        Ok(())
    );
}

#[test]
fn accepts_an_empty_rule_map_for_a_non_object_token() {
    assert_eq!(
        validate_token_response(&json("[]"), &BTreeMap::new(), "srv"),
        Ok(())
    );
}

#[test]
fn matches_a_string_field() {
    assert_eq!(
        validate_token_response(
            &json(r#"{"scope":"read"}"#),
            &rules(r#"{"scope":"read"}"#),
            "srv"
        ),
        Ok(())
    );
}

#[test]
fn matches_an_access_token_rule() {
    let response = TokenResponseFixture::from_json(&json(r#"{"access_token":"up-1"}"#));
    assert_eq!(
        validate_typed_token_response(
            &response.view(),
            &rules(r#"{"access_token":"up-1"}"#),
            "srv"
        ),
        Ok(())
    );
}

#[test]
fn matches_a_refresh_token_rule() {
    let response = TokenResponseFixture::from_json(&json(r#"{"refresh_token":"refresh-1"}"#));
    assert_eq!(
        validate_typed_token_response(
            &response.view(),
            &rules(r#"{"refresh_token":"refresh-1"}"#),
            "srv"
        ),
        Ok(())
    );
}

#[test]
fn matches_an_id_token_rule() {
    let response = TokenResponseFixture::from_json(&json(r#"{"id_token":"id-1"}"#));
    assert_eq!(
        validate_typed_token_response(&response.view(), &rules(r#"{"id_token":"id-1"}"#), "srv"),
        Ok(())
    );
}

#[test]
fn matches_typed_non_secret_modeled_fields() {
    let response = TokenResponseFixture::from_json(&json(
        r#"{"token_type":"Bearer","scope":"read","expires_in":60}"#,
    ));
    assert_eq!(
        validate_typed_token_response(
            &response.view(),
            &rules(r#"{"token_type":"Bearer","scope":"read","expires_in":"60"}"#),
            "srv"
        ),
        Ok(())
    );
}

#[test]
fn matches_boolean_expires_in() {
    let response = TokenResponseFixture::from_json(&json(r#"{"expires_in":true}"#));
    assert_eq!(
        validate_typed_token_response(&response.view(), &rules(r#"{"expires_in":"true"}"#), "srv"),
        Ok(())
    );
}

#[test]
fn redacts_an_access_token_mismatch() {
    let response = TokenResponseFixture::from_json(&json(r#"{"access_token":"up-secret"}"#));
    let failure = validate_typed_token_response(
        &response.view(),
        &rules(r#"{"access_token":"expected-secret"}"#),
        "srv",
    )
    .unwrap_err();
    assert_eq!(
        failure.message,
        "OAuth token rejected: 'access_token' = '[REDACTED]', expected '[REDACTED]'"
    );
    assert!(!failure.message.contains("up-secret"));
    assert!(!failure.message.contains("expected-secret"));
}

#[test]
fn redacts_an_absent_refresh_token_rule() {
    let response = TokenResponseFixture::from_json(&json(r#"{"access_token":"up-1"}"#));
    let failure = validate_typed_token_response(
        &response.view(),
        &rules(r#"{"refresh_token":"expected-secret"}"#),
        "srv",
    )
    .unwrap_err();
    assert_eq!(
        failure.message,
        "OAuth token rejected: 'refresh_token' = '[REDACTED]', expected '[REDACTED]'"
    );
    assert!(!failure.message.contains("expected-secret"));
}

#[test]
fn matches_a_dot_path_in_provider_extensions() {
    let response = TokenResponseFixture::from_json(&json(
        r#"{"access_token":"up-1","team":{"enterprise_id":"e1"}}"#,
    ));
    assert_eq!(
        validate_typed_token_response(
            &response.view(),
            &rules(r#"{"team.enterprise_id":"e1"}"#),
            "srv"
        ),
        Ok(())
    );
}

#[test]
fn reports_a_string_mismatch() {
    let failure = validate_token_response(
        &json(r#"{"scope":"write"}"#),
        &rules(r#"{"scope":"read"}"#),
        "srv",
    )
    .unwrap_err();
    assert_eq!(
        failure,
        expected_failure(
            "scope",
            "OAuth token rejected: 'scope' = 'write', expected 'read'"
        )
    );
}

#[test]
fn compares_strings_case_sensitively() {
    let failure = validate_token_response(
        &json(r#"{"scope":"READ"}"#),
        &rules(r#"{"scope":"read"}"#),
        "srv",
    )
    .unwrap_err();
    assert_eq!(
        failure,
        expected_failure(
            "scope",
            "OAuth token rejected: 'scope' = 'READ', expected 'read'"
        )
    );
}

#[test]
fn matches_an_integer_with_a_string_rule() {
    assert_eq!(
        validate_token_response(
            &json(r#"{"org_id":12345}"#),
            &rules(r#"{"org_id":"12345"}"#),
            "srv"
        ),
        Ok(())
    );
}

#[test]
fn reports_an_integer_mismatch() {
    let failure = validate_token_response(
        &json(r#"{"org_id":12345}"#),
        &rules(r#"{"org_id":"12346"}"#),
        "srv",
    )
    .unwrap_err();
    assert_eq!(
        failure,
        expected_failure(
            "org_id",
            "OAuth token rejected: 'org_id' = '12345', expected '12346'"
        )
    );
}

#[test]
fn matches_a_negative_zero_integer() {
    assert_eq!(
        validate_token_response(&json(r#"{"n":-0}"#), &rules(r#"{"n":"0"}"#), "srv"),
        Ok(())
    );
}

#[test]
fn matches_a_big_integer_beyond_i64() {
    let digits = "123456789012345678901234567890";
    let token = json(r#"{"n":123456789012345678901234567890}"#);
    assert_eq!(
        validate_token_response(&token, &rules(&format!(r#"{{"n":"{digits}"}}"#)), "srv"),
        Ok(())
    );
}

#[test]
fn matches_a_whole_float_with_its_dotted_text() {
    assert_eq!(
        validate_token_response(
            &json(r#"{"expires_in":300.0}"#),
            &rules(r#"{"expires_in":"300.0"}"#),
            "srv"
        ),
        Ok(())
    );
}

#[test]
fn reports_a_whole_float_mismatch() {
    let failure = validate_token_response(
        &json(r#"{"expires_in":300.0}"#),
        &rules(r#"{"expires_in":300}"#),
        "srv",
    )
    .unwrap_err();
    assert_eq!(
        failure,
        expected_failure(
            "expires_in",
            "OAuth token rejected: 'expires_in' = '300.0', expected '300'"
        )
    );
}

#[test]
fn matches_a_negative_zero_float() {
    assert_eq!(
        validate_token_response(&json(r#"{"n":-0.0}"#), &rules(r#"{"n":"-0.0"}"#), "srv"),
        Ok(())
    );
}

#[test]
fn matches_a_zero_float() {
    assert_eq!(
        validate_token_response(&json(r#"{"n":0.0}"#), &rules(r#"{"n":"0.0"}"#), "srv"),
        Ok(())
    );
}

#[test]
fn matches_a_small_float_in_python_exponent_form() {
    assert_eq!(
        validate_token_response(&json(r#"{"n":1e-7}"#), &rules(r#"{"n":"1e-07"}"#), "srv"),
        Ok(())
    );
}

#[test]
fn reports_a_small_float_message() {
    let failure = validate_token_response(
        &json(r#"{"n":1e-7}"#),
        &rules(r#"{"n":"0.0000001"}"#),
        "srv",
    )
    .unwrap_err();
    assert_eq!(
        failure,
        expected_failure(
            "n",
            "OAuth token rejected: 'n' = '1e-07', expected '0.0000001'"
        )
    );
}

#[test]
fn matches_a_large_float_in_python_exponent_form() {
    assert_eq!(
        validate_token_response(&json(r#"{"n":1e20}"#), &rules(r#"{"n":"1e+20"}"#), "srv"),
        Ok(())
    );
}

#[test]
fn matches_the_plain_float_notation_boundaries() {
    assert_eq!(
        validate_token_response(&json(r#"{"n":0.0001}"#), &rules(r#"{"n":"0.0001"}"#), "srv"),
        Ok(())
    );
    assert_eq!(
        validate_token_response(
            &json(r#"{"n":9999999999999998.0}"#),
            &rules(r#"{"n":"9999999999999998.0"}"#),
            "srv"
        ),
        Ok(())
    );
}

#[test]
fn matches_the_scientific_notation_boundary() {
    assert_eq!(
        validate_token_response(&json(r#"{"n":1e16}"#), &rules(r#"{"n":"1e+16"}"#), "srv"),
        Ok(())
    );
}

#[test]
fn matches_an_overflowing_float_as_infinity() {
    assert_eq!(
        validate_token_response(&json(r#"{"n":1e400}"#), &rules(r#"{"n":"inf"}"#), "srv"),
        Ok(())
    );
    assert_eq!(
        validate_token_response(&json(r#"{"n":-1e400}"#), &rules(r#"{"n":"-inf"}"#), "srv"),
        Ok(())
    );
}

#[test]
fn matches_a_bool_with_its_json_spelling() {
    assert_eq!(
        validate_token_response(
            &json(r#"{"verified":true}"#),
            &rules(r#"{"verified":"true"}"#),
            "srv"
        ),
        Ok(())
    );
    assert_eq!(
        validate_token_response(
            &json(r#"{"verified":false}"#),
            &rules(r#"{"verified":"false"}"#),
            "srv"
        ),
        Ok(())
    );
}

#[test]
fn matches_a_bool_against_a_bool_rule() {
    assert_eq!(
        validate_token_response(
            &json(r#"{"verified":true}"#),
            &rules(r#"{"verified":true}"#),
            "srv"
        ),
        Ok(())
    );
}

#[test]
fn rejects_the_python_spelling_of_a_bool() {
    let failure = validate_token_response(
        &json(r#"{"verified":true}"#),
        &rules(r#"{"verified":"True"}"#),
        "srv",
    )
    .unwrap_err();
    assert_eq!(
        failure,
        expected_failure(
            "verified",
            "OAuth token rejected: 'verified' = 'True', expected 'True'"
        )
    );
}

#[test]
fn treats_a_null_token_value_as_absent() {
    let failure = validate_token_response(
        &json(r#"{"org_id":null}"#),
        &rules(r#"{"org_id":"1"}"#),
        "srv",
    )
    .unwrap_err();
    assert_eq!(
        failure,
        expected_failure(
            "org_id",
            "OAuth token rejected: required field 'org_id' is absent"
        )
    );
}

#[test]
fn reports_an_absent_field() {
    let failure = validate_token_response(
        &json(r#"{"access_token":"token"}"#),
        &rules(r#"{"org_id":"1"}"#),
        "srv",
    )
    .unwrap_err();
    assert_eq!(
        failure,
        expected_failure(
            "org_id",
            "OAuth token rejected: required field 'org_id' is absent"
        )
    );
}

#[test]
fn treats_a_non_object_token_as_all_absent() {
    let failure = validate_token_response(&json(r#""text""#), &rules(r#"{"org_id":"1"}"#), "srv")
        .unwrap_err();
    assert_eq!(
        failure,
        expected_failure(
            "org_id",
            "OAuth token rejected: required field 'org_id' is absent"
        )
    );
}

#[test]
fn walks_a_dot_path() {
    assert_eq!(
        validate_token_response(
            &json(r#"{"team":{"enterprise_id":"e1"}}"#),
            &rules(r#"{"team.enterprise_id":"e1"}"#),
            "srv"
        ),
        Ok(())
    );
}

#[test]
fn prefers_a_whole_dotted_key() {
    assert_eq!(
        validate_token_response(
            &json(r#"{"team":{"enterprise_id":"nested"},"team.enterprise_id":"flat"}"#),
            &rules(r#"{"team.enterprise_id":"flat"}"#),
            "srv"
        ),
        Ok(())
    );
}

#[test]
fn walks_when_the_whole_dotted_key_is_null() {
    assert_eq!(
        validate_token_response(
            &json(r#"{"team":{"enterprise_id":"nested"},"team.enterprise_id":null}"#),
            &rules(r#"{"team.enterprise_id":"nested"}"#),
            "srv"
        ),
        Ok(())
    );
}

#[test]
fn stops_the_dot_walk_at_a_non_object() {
    let failure = validate_token_response(
        &json(r#"{"team":"text"}"#),
        &rules(r#"{"team.enterprise_id":"e1"}"#),
        "srv",
    )
    .unwrap_err();
    assert_eq!(
        failure,
        expected_failure(
            "team.enterprise_id",
            "OAuth token rejected: required field 'team.enterprise_id' is absent"
        )
    );
}

#[test]
fn stops_the_dot_walk_at_a_missing_part() {
    let failure = validate_token_response(
        &json(r#"{"team":{}}"#),
        &rules(r#"{"team.enterprise_id":"e1"}"#),
        "srv",
    )
    .unwrap_err();
    assert_eq!(
        failure,
        expected_failure(
            "team.enterprise_id",
            "OAuth token rejected: required field 'team.enterprise_id' is absent"
        )
    );
}

#[test]
fn treats_a_null_dot_path_end_as_absent() {
    let failure = validate_token_response(
        &json(r#"{"team":{"enterprise_id":null}}"#),
        &rules(r#"{"team.enterprise_id":"e1"}"#),
        "srv",
    )
    .unwrap_err();
    assert_eq!(
        failure,
        expected_failure(
            "team.enterprise_id",
            "OAuth token rejected: required field 'team.enterprise_id' is absent"
        )
    );
}

#[test]
fn reports_the_first_failing_rule_in_key_order() {
    let failure =
        validate_token_response(&json("{}"), &rules(r#"{"z":"1","a":"x"}"#), "srv").unwrap_err();
    assert_eq!(
        failure,
        expected_failure("a", "OAuth token rejected: required field 'a' is absent")
    );
}

#[test]
fn matches_a_container_by_its_json_text() {
    assert_eq!(
        validate_token_response(
            &json(r#"{"scopes":["a","b"]}"#),
            &rules(r#"{"scopes":["a","b"]}"#),
            "srv"
        ),
        Ok(())
    );
}

#[test]
fn reports_a_null_rule_as_none() {
    let failure =
        validate_token_response(&json(r#"{"x":"anything"}"#), &rules(r#"{"x":null}"#), "srv")
            .unwrap_err();
    assert_eq!(
        failure,
        expected_failure(
            "x",
            "OAuth token rejected: 'x' = 'anything', expected 'None'"
        )
    );
}

#[test]
fn reports_a_container_mismatch_in_json_text() {
    let failure = validate_token_response(
        &json(r#"{"scopes":["a"]}"#),
        &rules(r#"{"scopes":["b"]}"#),
        "srv",
    )
    .unwrap_err();
    assert_eq!(
        failure,
        expected_failure(
            "scopes",
            r#"OAuth token rejected: 'scopes' = '["a"]', expected '["b"]'"#
        )
    );
}
