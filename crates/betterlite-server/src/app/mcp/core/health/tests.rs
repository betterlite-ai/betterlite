#![cfg(test)]

use std::collections::BTreeMap;
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::managed_resource_rows::mcp::McpStatus;
use betterlite_mcp::server_health::check::ServerHealthChecks as _;
use betterlite_mcp::server_health::instructions::ServerInstructions as _;
use betterlite_mcp::server_health::ports::AllowedServers;
use betterlite_mcp::server_record::MCPServer;

use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for, state_in};

const SERVER: &str =
    r#"{"server_id":"docs","name":"docs","transport":"http","static_headers":{"x-scope":"admin"}}"#;

#[tokio::test]
async fn reload_clears_the_shared_instructions_and_probe_time() {
    let state = state_for(&empty_config());
    let first = McpState::shared(&state);
    let second = McpState::shared(&state);
    let server = serde_json::from_str(SERVER).unwrap();
    assert!(Arc::ptr_eq(&first.core.health, &second.core.health));
    let health = &first.core.health;
    assert!(!health.instructions_are_ready(&server));
    health.remember_instructions("docs", Some("Look up docs"));
    assert!(second.core.health.instructions_are_ready(&server));
    health.record_instructions_probe("docs");
    assert!(health.last_probe_within_cooldown("docs"));
    state
        .shared
        .mcp_registry
        .reload_servers_from_database()
        .await
        .unwrap();
    assert!(!health.last_probe_within_cooldown("docs"));
    assert!(!health.instructions_are_ready(&server));
}

#[tokio::test]
async fn only_per_user_headers_switch_to_reachability() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let personal: MCPServer = serde_json::from_str(
        r#"{"server_id":"user","name":"user","transport":"http","static_headers":{"X":"${TOKEN}"},"env_vars":[{"name":"TOKEN","scope":"user"}]}"#,
    ).unwrap();
    assert!(mcp.core.health.uses_reachability(&personal));
    let ordinary = serde_json::from_str(SERVER).unwrap();
    assert!(!mcp.core.health.uses_reachability(&ordinary));
}

struct Grants;

impl AllowedServers for Grants {
    fn allowed_server_ids(&self, _auth: Option<&UserAPIKeyAuth>) -> Vec<String> {
        vec!["docs".to_owned()]
    }
}

#[tokio::test]
async fn access_is_closed_until_identity_supplies_grants() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let sources = &mcp.core.health_sources;
    assert!(sources.allowed_server_ids(None).is_empty());
    sources
        .allowed
        .set(Box::new(Grants))
        .map_err(|_duplicate| ())
        .unwrap();
    assert_eq!(sources.allowed_server_ids(None), ["docs"]);
}

#[tokio::test]
async fn session_source_receives_headers_and_configured_timeout() {
    let environment = BTreeMap::from([(
        "LITELLM_MCP_HEALTH_CHECK_TIMEOUT".to_owned(),
        "7".to_owned(),
    )]);
    let state = state_in(&empty_config(), environment);
    let mcp = McpState::shared(&state);
    let server = serde_json::from_str(SERVER).unwrap();
    let health = &mcp.core.health;
    assert_eq!(health.session_health(&server).await.0, McpStatus::Unknown);
    mcp.core
        .health_sources
        .sessions
        .set(Box::new(|record, headers, limit| {
            assert_eq!(record.fields.server_id, "docs");
            assert_eq!(headers.unwrap()["x-scope"], "admin");
            assert_eq!(limit, Duration::from_secs(7));
            Box::pin(async { Ok(Some("Instructions".to_owned())) })
        }))
        .map_err(|_duplicate| ())
        .unwrap();
    assert_eq!(
        health.session_health(&server).await,
        (McpStatus::Healthy, None)
    );
    assert!(health.instructions_are_ready(&server));
}

#[tokio::test(start_paused = true)]
async fn session_deadline_and_cancellation_end_an_unresponsive_probe() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let server = serde_json::from_str(SERVER).unwrap();
    let sources = &mcp.core.health_sources;
    sources
        .sessions
        .set(Box::new(|_record, _headers, _limit| Box::pin(pending())))
        .map_err(|_duplicate| ())
        .unwrap();
    let health = &mcp.core.health;
    assert_eq!(health.session_health(&server).await.0, McpStatus::Unhealthy);
    sources.cancel.cancel();
    assert_eq!(health.session_health(&server).await.0, McpStatus::Unknown);
}
