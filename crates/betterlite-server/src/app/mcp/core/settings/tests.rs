#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;

use super::McpSettings;

fn settings(variables: &[(&str, &str)]) -> McpSettings {
    let environment: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("{}")
    .unwrap();
    McpSettings::new(&config, &environment)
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

#[test]
fn the_mcp_client_timeout_takes_an_explicit_request_timeout_or_600_seconds() {
    assert_eq!(settings(&[]).client_timeout, Duration::from_secs(600));
    let configured = settings(&[("REQUEST_TIMEOUT", "30")]);
    assert_eq!(configured.client_timeout, Duration::from_secs(30));
}
