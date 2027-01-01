#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::{ROW_FINGERPRINT, protected, row_parameters};

#[rstest]
#[case::azure("azure_ad_token")]
#[case::aws("aws_session_token")]
#[case::client("client_secret")]
fn tokens_distinguish_rows(#[case] field: &str) {
    let mut row = JsonObject::from([("model".to_owned(), Json::Text("ollama/*".to_owned()))]);
    row.insert(field.to_owned(), Json::Text("first".to_owned()));
    let first = row_parameters(row.clone()).unwrap();
    row.insert(field.to_owned(), Json::Text("second".to_owned()));
    let second = row_parameters(row).unwrap();
    assert_eq!(first.text(field).unwrap(), hash_token("first"));
    assert_eq!(second.text(field).unwrap(), hash_token("second"));
    assert_ne!(
        first.text(ROW_FINGERPRINT).unwrap(),
        second.text(ROW_FINGERPRINT).unwrap()
    );
}

#[test]
fn protects_nested_secrets() {
    let raw: Json = serde_json::from_str(
        r#"{"vertex_credentials":{"private_key":"key"},"headers":["token",null,true,42]}"#,
    )
    .unwrap();
    let expected: Json = serde_json::from_str(&format!(
        r#"{{"vertex_credentials":{{"private_key":"{}"}},"headers":["{}",null,true,42]}}"#,
        hash_token("key"),
        hash_token("token"),
    ))
    .unwrap();
    assert_eq!(protected(&raw), expected);
}

#[test]
fn endpoint_fields_survive() {
    let raw: JsonObject = serde_json::from_str(
        r#"{"model":"ollama/*","api_base":"http://localhost","api_version":"v2",
            "api_key":"sk-provider","aws_session_token":null}"#,
    )
    .unwrap();
    let fields = row_parameters(raw).unwrap();
    assert_eq!(fields.text("api_version"), Some("v2"));
    assert_eq!(fields.text("api_base"), Some("http://localhost"));
    assert_eq!(fields.text("api_key"), Some("sk-provider"));
    let minimal = serde_json::from_str(
        r#"{"model":"ollama/*","api_base":"http://localhost","api_version":"v2"}"#,
    )
    .unwrap();
    let equivalent = row_parameters(minimal).unwrap();
    assert_eq!(
        fields.text(ROW_FINGERPRINT).unwrap(),
        equivalent.text(ROW_FINGERPRINT).unwrap()
    );
}
