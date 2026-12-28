#![cfg(test)]

use crate::app::mcp::identity::Callers;
use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::mcp_bearer_credentials::Settings as Signing;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;

#[tokio::test]
async fn identity_uses_proxy_defaults() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let callers = mcp.identity.callers.as_ref().unwrap();
    let settings = &callers.bridge.subjects.settings;
    assert_eq!(settings.admin_name, "default_user_id");
    assert_eq!(settings.cli_token_hours, 24);
    assert!(settings.master_key.is_none());
    assert!(settings.global_issuer.is_none());
    assert!(settings.issuers.is_empty());
    assert!(!settings.custom_auth);
    assert!(!settings.oidc_userinfo_enabled);
    assert!(!callers.bridge.settings.jwt_client_field_set);
    assert!(matches!(callers.request.signing, Signing::Absent));
    assert_eq!(callers.request.client_side_auth_header_name, "x-mcp-auth");
}

fn configured() -> Config {
    let lookup = BTreeMap::from([
        ("JWT_ISSUER".to_owned(), "https://global.test".to_owned()),
        ("CLI_JWT_EXPIRATION_HOURS".to_owned(), "36".to_owned()),
    ]);
    ConfigLoader { lookup }
        .load(
            "general_settings:
  master_key: sk-secret
  custom_auth: example.auth
  mcp_client_side_auth_header_name: x-secret
  mcp_session_token_signing: {algorithm: RS256, kid: current, private_key: pem}
  litellm_jwtauth:
    oidc_userinfo_enabled: true
    oidc_userinfo_endpoint: https://issuer.test/info
    issuers:
      - issuer: https://first.test
        audience: api
      - issuer: https://second.test
        audience: cli
",
        )
        .unwrap()
}

#[tokio::test]
async fn loaded_settings_feed_all_four_consumers() {
    let state = state_for(&configured());
    let values: BTreeMap<String, JsonValue> = serde_json::from_str(
        r#"{"mcp_allowed_clients":[],"litellm_jwtauth":{"mcp_client_id_jwt_field":"azp"}}"#,
    )
    .unwrap();
    state
        .shared
        .general_settings
        .state
        .config
        .lock()
        .await
        .general_settings
        .load_yaml(values);
    let mcp = McpState::shared(&state);
    let callers = mcp.identity.callers.as_ref().unwrap();
    check_settings(callers);
}

fn check_settings(callers: &Callers) {
    let settings = &callers.writes.subjects.settings;
    assert_eq!(
        settings.master_key.as_ref().unwrap().expose_secret(),
        "sk-secret"
    );
    assert_eq!(settings.cli_token_hours, 36);
    assert_eq!(
        settings.global_issuer.as_deref(),
        Some("https://global.test")
    );
    assert_eq!(
        settings.issuers,
        ["https://first.test", "https://second.test"]
    );
    assert!(settings.custom_auth);
    assert!(settings.oidc_userinfo_enabled);
    assert_eq!(callers.live.admin_name, settings.admin_name);
    assert_eq!(
        callers.live.master_key.as_ref().unwrap().expose_secret(),
        "sk-secret"
    );
    assert_eq!(
        callers.request.master_key.as_ref().unwrap().expose_secret(),
        "sk-secret"
    );
    assert_eq!(
        callers
            .bridge
            .settings
            .master_key
            .as_ref()
            .unwrap()
            .expose_secret(),
        "sk-secret"
    );
    assert!(callers.bridge.settings.jwt_client_field_set);
    assert!(matches!(callers.request.signing, Signing::Resolved(_)));
    assert_eq!(callers.request.client_side_auth_header_name, "x-secret");
}
