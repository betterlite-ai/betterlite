#![cfg(test)]

use std::sync::Arc;

use betterlite_mcp::registry::public_list::PublicMcpServers as _;
use betterlite_server_mcp::mcp::server_admin::ports::PublicServerSetting as _;

use super::RegistryPublicServers;
use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for};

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
        .public_mcp_servers()
        .to_vec();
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
