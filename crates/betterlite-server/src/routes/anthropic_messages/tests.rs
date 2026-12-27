#![cfg(test)]

use betterlite_core::api::messages_advisor::credentials::validate_api_base;
use serde_json::json;

use super::advisor_policy;
use crate::routes::tests::{empty_config, state_for};

mod auth;

const REQUEST_BODY: &str = "{\"model\":\"messages-test\",\"max_tokens\":16,\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}]}";

#[tokio::test]
async fn db_override_user_url_validation_advisor() {
    let state = state_for(&empty_config());
    let (settings, validator) = advisor_policy(&state);
    let base = "https://127.0.0.1";
    assert!(
        validate_api_base(base, &settings, &validator)
            .await
            .is_err()
    );
    state
        .shared
        .config_sync
        .runtime_overrides
        .set_user_url_validation(false);
    validate_api_base(base, &settings, &validator)
        .await
        .unwrap();
    assert!(
        validate_api_base("http://127.0.0.1", &settings, &validator)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn db_override_user_url_allowed_hosts_advisor() {
    let state = state_for(&empty_config());
    let (settings, validator) = advisor_policy(&state);
    let base = "https://127.0.0.1";
    assert!(
        validate_api_base(base, &settings, &validator)
            .await
            .is_err()
    );
    state
        .shared
        .config_sync
        .runtime_overrides
        .set_user_url_allowed_hosts(json!(["127.0.0.1:443"]))
        .unwrap();
    validate_api_base(base, &settings, &validator)
        .await
        .unwrap();
    assert!(
        validate_api_base("https://127.0.0.1:444", &settings, &validator)
            .await
            .is_err()
    );
}
