#![cfg(test)]

use crate::api::request_destination::RequestData;

use super::strip_user_api_key_prefix;

#[test]
fn strips_spoofed_identity_fields() {
    let mut data: RequestData = serde_json::from_str(
        r#"{"metadata":{"user_api_key_hash":"forged","tenant":"primary","nested":{"user_api_key_note":"kept"}},"litellm_metadata":{"user_api_key_alias":"forged","tenant":"secondary"},"user":"caller"}"#,
    )
    .expect("request metadata");
    strip_user_api_key_prefix(&mut data);
    let expected: RequestData = serde_json::from_str(
        r#"{"metadata":{"tenant":"primary","nested":{"user_api_key_note":"kept"}},"litellm_metadata":{"tenant":"secondary"},"user":"caller"}"#,
    )
    .expect("safe metadata");
    assert_eq!(
        data, expected,
        "identity fields are removed before later stages"
    );
}
