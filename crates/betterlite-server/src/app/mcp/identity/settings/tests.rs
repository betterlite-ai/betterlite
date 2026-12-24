#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::mcp_bearer_credentials::Settings as SigningConfig;
use secrecy::ExposeSecret as _;

use super::IdentitySettings;
use crate::app::mcp::core::settings::McpSettings;

const CONFIGURED: &str = "general_settings:
  master_key: sk-master
  custom_auth: custom_auth_basic.user_api_key_auth
  mcp_client_side_auth_header_name: x-gateway-auth
  mcp_allowed_clients: [{alias: cursor, value: cursor-client}]
  litellm_jwtauth:
    oidc_userinfo_enabled: true
    mcp_client_id_jwt_field: azp
    issuers: [{issuer: https://idp.example.test, audience: api}]
";

fn settings(source: &str, variables: &[(&str, &str)]) -> IdentitySettings {
    let environment: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(source)
    .unwrap();
    IdentitySettings::new(&McpSettings::new(&config, &environment), &config)
}

#[test]
fn settings_take_litellm_defaults_when_nothing_is_set() {
    let defaults = settings("{}", &[]);
    let subjects = &defaults.subjects;
    assert!(subjects.master_key.is_none());
    assert_eq!(subjects.admin_name, "default_user_id");
    assert!(!subjects.custom_auth);
    assert!(!subjects.oidc_userinfo_enabled);
    assert_eq!(subjects.global_issuer, None);
    assert!(subjects.issuers.is_empty());
    assert_eq!(subjects.cli_token_hours, 24);
    assert_eq!(defaults.live.admin_name, "default_user_id");
    assert!(defaults.live.master_key.is_none());
    assert!(matches!(defaults.request.signing, SigningConfig::Absent));
    assert_eq!(defaults.request.client_side_auth_header_name, "x-mcp-auth");
    assert!(!defaults.bridge.jwt_client_field_set);
}

#[test]
fn settings_read_the_master_key_issuers_and_jwt_issuer_as_litellm_does() {
    let read = settings(
        CONFIGURED,
        &[
            ("JWT_ISSUER", "https://global.example.test"),
            ("CLI_JWT_EXPIRATION_HOURS", "6"),
        ],
    );
    let subjects = &read.subjects;
    let master_key = subjects.master_key.as_ref().unwrap();
    assert_eq!(master_key.expose_secret(), "sk-master");
    assert!(subjects.custom_auth);
    assert!(subjects.oidc_userinfo_enabled);
    assert_eq!(
        subjects.global_issuer.as_deref(),
        Some("https://global.example.test")
    );
    assert_eq!(subjects.issuers, ["https://idp.example.test"]);
    assert_eq!(subjects.cli_token_hours, 6);
    assert_eq!(
        read.live.master_key.as_ref().unwrap().expose_secret(),
        "sk-master"
    );
    assert_eq!(
        read.request.master_key.as_ref().unwrap().expose_secret(),
        "sk-master"
    );
    assert_eq!(
        read.bridge.master_key.as_ref().unwrap().expose_secret(),
        "sk-master"
    );
    assert_eq!(read.request.client_side_auth_header_name, "x-gateway-auth");
    assert!(read.bridge.jwt_client_field_set);
}

#[test]
fn the_jwt_client_field_needs_an_allowlist() {
    let source = "general_settings:\n  litellm_jwtauth:\n    mcp_client_id_jwt_field: azp\n";
    assert!(!settings(source, &[]).bridge.jwt_client_field_set);
}

#[test]
fn request_admission_and_the_bridge_mint_share_one_derived_key_cache() {
    let read = settings(CONFIGURED, &[]);
    assert!(Arc::ptr_eq(&read.derived_keys, &read.bridge.derived_keys));
}
