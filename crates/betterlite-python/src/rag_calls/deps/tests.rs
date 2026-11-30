#![cfg(test)]

use betterlite_core::rag::ingestion::credentials::CredentialLookup as _;

use super::*;

const INGEST: &str = r#"{
    "entry": "ingest",
    "credentials": [
        {"credential_name": "openai-creds", "credential_values": {"api_key": "sk-stored"}}
    ]
}"#;

#[test]
fn request_stored_credential_resolves_from_the_session_wire() {
    let wire: SessionWire = serde_json::from_str(INGEST).unwrap();
    let deps = build(&wire).unwrap();
    let values = deps.credentials.credential_values("openai-creds").unwrap();
    assert!(values.0.contains_key("api_key"));
}

#[test]
fn request_unknown_credential_name_is_not_found() {
    let wire: SessionWire = serde_json::from_str(INGEST).unwrap();
    let deps = build(&wire).unwrap();
    let failure = deps
        .credentials
        .credential_values("other-creds")
        .unwrap_err();
    assert!(failure.to_string().contains("other-creds"));
}
