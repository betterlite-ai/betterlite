#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::public_list::PublicMcpServers as _;
use betterlite_mcp::registry::public_servers::PublicServers as _;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::server_admin::ports::PublicServerSetting as _;
use betterlite_server_ops::server_registries::mcp::public_source::OverridePublicServers;

use super::RegistryPublicServers;
use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

#[tokio::test]
async fn set_changes_the_list_the_next_registry_read_sees() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let setting = RegistryPublicServers {
        registry: Arc::clone(&mcp.core.registry.servers),
    };
    setting
        .set(vec!["github".to_owned(), "linear".to_owned()])
        .await;
    let public = state
        .shared
        .mcp_registry
        .servers
        .read()
        .await
        .public_mcp_servers();
    assert_eq!(public, ["github".to_owned(), "linear".to_owned()]);
}

#[tokio::test]
async fn get_reads_the_list_the_registry_holds_now() {
    let state = state_for(&empty_config());
    let setting = RegistryPublicServers {
        registry: Arc::clone(&state.shared.mcp_registry.servers),
    };
    assert!(setting.get().await.is_empty());
    state
        .shared
        .mcp_registry
        .servers
        .write()
        .await
        .set_public_mcp_servers(vec!["github".to_owned()]);
    assert_eq!(setting.get().await, ["github".to_owned()]);
}

fn stored(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

// the registry startup builds: a private docs server whose public list lives in the state's override store
async fn over_the_store(state: &ServerState) -> MCPServer {
    let mut record: MCPServer =
        serde_json::from_str(r#"{"server_id":"docs","name":"Docs","transport":"http"}"#).unwrap();
    record.fields.available_on_public_internet = false;
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: true,
        internal_ip_ranges: None,
    };
    let source = OverridePublicServers {
        overrides: Arc::clone(&state.shared.config_sync.runtime_overrides),
        startup: Vec::new(),
    };
    let registry = ServerRegistry::new(settings, vec![record.clone()], Vec::new());
    *state.shared.mcp_registry.servers.write().await =
        registry.with_public_source(Arc::new(source));
    record
}

#[tokio::test]
async fn db_override_public_mcp_servers_ip_access() {
    let state = state_for(&empty_config());
    let record = over_the_store(&state).await;
    let servers = &state.shared.mcp_registry.servers;
    let outside = Some("8.8.8.8");
    assert!(servers.read().await.server_by_id("docs", outside).is_none());
    let overrides = &state.shared.config_sync.runtime_overrides;
    overrides.set("public_mcp_servers", stored(r#"["docs"]"#));
    let registry = servers.read().await;
    assert!(registry.server_by_id("docs", outside).is_some());
    assert!(registry.is_accessible_from_ip(&record, outside));
    assert!(registry.is_server_public("docs", None));
    drop(registry);
    overrides.set("public_mcp_servers", stored("[]"));
    assert!(servers.read().await.server_by_id("docs", outside).is_none());
}

#[tokio::test]
async fn db_override_public_mcp_servers_make_public() {
    let state = state_for(&empty_config());
    over_the_store(&state).await;
    let setting = RegistryPublicServers {
        registry: Arc::clone(&state.shared.mcp_registry.servers),
    };
    setting.set(vec!["docs".to_owned()]).await;
    let overrides = &state.shared.config_sync.runtime_overrides;
    assert_eq!(
        overrides.get("public_mcp_servers"),
        Some(stored(r#"["docs"]"#))
    );
    let servers = &state.shared.mcp_registry.servers;
    let published = servers.read().await.public_mcp_servers();
    assert_eq!(servers.read().await.public_servers(&published).len(), 1);
    overrides.set("public_mcp_servers", stored("[]"));
    assert!(setting.get().await.is_empty());
    assert!(servers.read().await.public_servers(&[]).is_empty());
}
