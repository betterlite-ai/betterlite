#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_mcp::credential_contracts::token_endpoint_auth::TokenEndpointAuthMethod;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::McpSettings;

fn settings(variables: &[(&str, &str)]) -> McpSettings {
    let environment: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let config = ConfigLoader {
        lookup: environment,
    }
    .load("{}")
    .unwrap();
    McpSettings::new(&config, config.sections.auth_cache.gateway_memory_ttl)
}

#[test]
fn settings_take_litellm_defaults_when_nothing_is_set() {
    let defaults = settings(&[]);
    assert_eq!(defaults.server_name, "litellm-mcp-server");
    assert_eq!(defaults.server_description, "MCP Server for LiteLLM");
    assert_eq!(defaults.prefix_separator, "-");
    assert!(!defaults.short_tool_prefix);
    assert_eq!(defaults.proxy_base_url, None);
    assert_eq!(defaults.jwt_issuer, None);
    assert!(defaults.sso_client.is_none());
    assert_eq!(defaults.toolset_ttl_secs, 60);
}

#[test]
fn settings_read_each_set_value() {
    let read = settings(&[
        ("LITELLM_MCP_SERVER_NAME", "gateway"),
        ("LITELLM_MCP_SERVER_DESCRIPTION", "Team tools"),
        ("MCP_TOOL_PREFIX_SEPARATOR", "_"),
        ("LITELLM_USE_SHORT_MCP_TOOL_PREFIX", "true"),
        ("PROXY_BASE_URL", " https://proxy.example.com/gw/ "),
        ("JWT_ISSUER", "https://idp.example.com"),
        ("GENERIC_TOKEN_ENDPOINT", "https://idp.example.com/token"),
        ("GENERIC_CLIENT_ID", "litellm"),
        ("GENERIC_CLIENT_SECRET", "client-secret"),
    ]);
    assert_eq!(read.server_name, "gateway");
    assert_eq!(read.server_description, "Team tools");
    assert_eq!(read.prefix_separator, "_");
    assert!(read.short_tool_prefix);
    assert_eq!(
        read.proxy_base_url.as_deref(),
        Some("https://proxy.example.com/gw")
    );
    assert_eq!(read.jwt_issuer.as_deref(), Some("https://idp.example.com"));
    let client = read.sso_client.unwrap();
    assert_eq!(client.token_endpoint, "https://idp.example.com/token");
    assert_eq!(client.client_id, "litellm");
}

#[test]
fn settings_count_empty_values_as_unset() {
    let read = settings(&[
        ("LITELLM_MCP_SERVER_NAME", ""),
        ("PROXY_BASE_URL", ""),
        ("JWT_ISSUER", ""),
        ("GENERIC_TOKEN_ENDPOINT", ""),
        ("GENERIC_CLIENT_ID", "litellm"),
        ("GENERIC_CLIENT_SECRET", "client-secret"),
    ]);
    assert_eq!(read.server_name, "litellm-mcp-server");
    assert_eq!(read.proxy_base_url, None);
    assert_eq!(read.jwt_issuer, None);
    assert!(read.sso_client.is_none());
}

#[test]
fn settings_drop_a_proxy_base_url_that_is_not_http() {
    let read = settings(&[("PROXY_BASE_URL", "ftp://proxy.example.com")]);
    assert_eq!(read.proxy_base_url, None);
}

#[rstest]
#[case::absent("", TokenEndpointAuthMethod::ClientSecretBasic)]
#[case::post("true", TokenEndpointAuthMethod::ClientSecretPost)]
#[case::enabled("1", TokenEndpointAuthMethod::ClientSecretPost)]
#[case::basic("false", TokenEndpointAuthMethod::ClientSecretBasic)]
fn sso_client_uses_the_configured_secret_and_flag(
    #[case] include: &str,
    #[case] auth: TokenEndpointAuthMethod,
) {
    let read = settings(&[
        ("GENERIC_TOKEN_ENDPOINT", "https://idp.example/token"),
        ("GENERIC_CLIENT_ID", "client"),
        ("GENERIC_CLIENT_SECRET", "secret"),
        ("GENERIC_INCLUDE_CLIENT_ID", include),
    ]);
    let client = read.sso_client.unwrap();
    assert_eq!(client.client_secret.expose_secret(), "secret");
    assert_eq!(client.auth_method, auth);
}

#[rstest]
#[case::id("", "secret")]
#[case::secret("client", "")]
fn incomplete_sso_credentials_are_disabled(#[case] id: &str, #[case] secret: &str) {
    let read = settings(&[
        ("GENERIC_TOKEN_ENDPOINT", "https://idp.example/token"),
        ("GENERIC_CLIENT_ID", id),
        ("GENERIC_CLIENT_SECRET", secret),
    ]);
    assert!(read.sso_client.is_none());
}

#[test]
fn zero_toolset_lifetime_is_preserved() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let settings = McpSettings::new(&config, 0.0_f64);
    assert_eq!(settings.toolset_ttl_secs, 0);
}
