#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use rstest::rstest;

use super::McpCore;
use crate::app::mcp::start;
use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for};
use crate::shared_ports::tests::support::capture_logs;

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
    let config = config_with(
        "{}",
        &[
            ("MCP_TOOL_PREFIX_SEPARATOR", "__"),
            ("LITELLM_ENABLE_MCP_STDIO", "true"),
            ("LITELLM_MCP_STDIO_EXTRA_COMMANDS", "company-tool"),
        ],
    );
    let state = state_for(&empty_config());
    let core = McpCore::build(&config, &state.shared);
    assert!(core.payload.stdio.enabled);
    assert!(core.payload.stdio.allowed_commands.contains("company-tool"));
    assert_eq!(core.payload.prefix_separator, "__");
    assert_eq!(core.settings.prefix_separator, "__");
}

#[tokio::test]
async fn start_initializes_the_area_and_primes_the_loaded_slots() {
    let state = state_for(&empty_config());
    let registry = &state.shared.mcp_registry;
    let servers = serde_json::from_str(
        r#"{"docs":{"server_id":"docs","url":"http://127.0.0.1:1/mcp","transport":"http"}}"#,
    )
    .unwrap();
    registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    // Loading also schedules tool ownership. Drain that task before counting the startup probe.
    registry.parts.tasks.close();
    registry.parts.tasks.wait().await;
    registry.parts.tasks.reopen();
    registry.slots.set_deferred("docs", true);
    start(&state).await;
    assert!(state.shared.mcp_area.get().is_some());
    assert_eq!(registry.parts.tasks.len(), 1);
    registry.slots.invalidate_state("docs");
    registry.parts.tasks.close();
    registry.parts.tasks.wait().await;
}

#[tokio::test]
async fn base_url_and_separator_warn_once_across_readers() {
    let config = config_with(
        "{}",
        &[
            ("MCP_TOOL_PREFIX_SEPARATOR", "!"),
            ("PROXY_BASE_URL", "ftp://invalid.example"),
        ],
    );
    let state = state_for(&config);
    let ((), logs) = capture_logs(|| {
        drop(McpState::shared(&state));
        drop(McpState::shared(&state));
    });
    let count = |key: &str| {
        logs.iter()
            .filter(|line| line.message.contains(key))
            .count()
    };
    assert_eq!(count("MCP_TOOL_PREFIX_SEPARATOR"), 1);
    assert_eq!(count("PROXY_BASE_URL"), 1);
}

#[tokio::test]
async fn toolset_ttl_comes_from_the_shared_auth_cache() {
    let state = state_for(&empty_config());
    state
        .shared
        .auth_cache
        .update_cache_ttl(Some(73.0_f64), None);
    assert_eq!(McpState::shared(&state).core.settings.toolset_ttl_secs, 73);
}
