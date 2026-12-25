#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use rstest::rstest;

use super::McpCore;
use crate::routes::tests::{empty_config, state_for};

fn config_with(source: &str, variables: &[(&str, &str)]) -> Config {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }.load(source).unwrap()
}

#[tokio::test]
async fn core_without_a_database_reads_the_servers_loaded_into_the_shared_registry() {
    let config = empty_config();
    let state = state_for(&config);
    let servers: JsonValue = serde_json::from_str(
        r#"{"docs": {"url": "https://mcp.example.com/mcp", "transport": "http"}}"#,
    )
    .unwrap();
    state
        .shared
        .mcp_registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    let core = McpCore::build(&config, &state.shared);
    assert!(Arc::ptr_eq(&core.registry, &state.shared.mcp_registry));
    assert!(state.shared.db.is_none());
    let held = core.registry.servers.read().await;
    assert_eq!(held.get_registry().len(), 1);
}

#[rstest]
#[case::no_servers("{}", false)]
#[case::id_jag_server(
    "mcp_servers:\n  ema:\n    url: https://mcp.example.com/mcp\n    auth_type: oauth2_id_jag\n",
    true
)]
#[case::other_auth(
    "mcp_servers:\n  docs:\n    url: https://mcp.example.com/mcp\n    auth_type: oauth2\n",
    false
)]
#[case::no_auth("mcp_servers:\n  docs:\n    url: https://mcp.example.com/mcp\n", false)]
#[tokio::test]
async fn core_reads_the_id_jag_declaration_from_the_config_servers(
    #[case] source: &str,
    #[case] declared: bool,
) {
    let config = config_with(source, &[]);
    let state = state_for(&empty_config());
    let core = McpCore::build(&config, &state.shared);
    assert_eq!(core.config_declares_id_jag, declared);
}

#[tokio::test]
async fn core_builds_the_sso_assertion_cache_from_its_section() {
    let state = state_for(&empty_config());
    let defaults = McpCore::build(&empty_config(), &state.shared);
    assert_eq!(defaults.sso_assertions.ttl, Duration::from_secs(60));
    assert_eq!(defaults.sso_assertions.max_size, 200);
    let config = config_with(
        "{}",
        &[
            ("MCP_SSO_ASSERTION_CACHE_TTL_SECONDS", "5"),
            ("MCP_OAUTH2_TOKEN_CACHE_MAX_SIZE", "7"),
        ],
    );
    let configured = McpCore::build(&config, &state.shared);
    assert_eq!(configured.sso_assertions.ttl, Duration::from_secs(5));
    assert_eq!(configured.sso_assertions.max_size, 7);
}

#[tokio::test]
async fn core_carries_the_payload_rules_of_the_config() {
    let config = config_with("{}", &[("MCP_TOOL_PREFIX_SEPARATOR", "__")]);
    let state = state_for(&empty_config());
    let core = McpCore::build(&config, &state.shared);
    assert_eq!(core.payload.prefix_separator, "__");
    assert_eq!(core.settings.prefix_separator, "__");
}
