#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::tls::VerifySetting;
use betterlite_core::api::messages_advisor::credentials::validate_api_base;
use rstest::rstest;
use serde_json::json;

use super::advisor_policy;
use crate::routes::tests::{empty_config, state_for, state_in};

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

#[rstest]
#[case::disabled(VerifySetting::Bool(false), "", true)]
#[case::enabled(VerifySetting::Bool(true), "", false)]
#[case::environment_disables(VerifySetting::Bool(true), "false", true)]
#[case::environment_enables(VerifySetting::Bool(false), "true", false)]
#[tokio::test]
async fn db_override_user_url_allowed_hosts_https_pinning(
    #[case] configured: VerifySetting,
    #[case] environment: &str,
    #[case] pinned: bool,
) {
    let mut config = empty_config();
    config.litellm_settings.ssl_verify = Some(configured);
    let state = state_in(
        &config,
        BTreeMap::from([("SSL_VERIFY".to_owned(), environment.to_owned())]),
    );
    let (_, validator) = advisor_policy(&state);
    state
        .shared
        .config_sync
        .runtime_overrides
        .set_user_url_allowed_hosts(json!(["localhost"]))
        .unwrap();
    let target = validator
        .validate_url("https://localhost:8443/path")
        .await
        .unwrap();
    assert_eq!(target.host_header, "localhost:8443");
    if pinned {
        assert!(matches!(
            target.url.as_str(),
            "https://127.0.0.1:8443/path" | "https://[::1]:8443/path"
        ));
    } else {
        assert_eq!(target.url, "https://localhost:8443/path");
    }
}
