#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_mcp::ceilings::live::ExpansionReads as _;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_grants::RegistryGrantReads as _;
use betterlite_mcp::server_record::MCPServer;
use tokio::sync::RwLock;

use super::{LiveRegistry, RegistryView};

const CONFIG_SERVER: &str =
    r#"{"server_id":"config-1","name":"github","alias":"gh","transport":"http"}"#;
const DB_SERVER: &str = r#"{"server_id":"db-1","name":"jira","transport":"http"}"#;

fn registry() -> ServerRegistry {
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    ServerRegistry::new(
        settings,
        vec![server(CONFIG_SERVER)],
        vec![server(DB_SERVER)],
    )
}

fn server(text: &str) -> MCPServer {
    serde_json::from_str(text).unwrap()
}

fn names(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

// a name or alias becomes its server id, and an unknown entry stays for the access check
#[tokio::test]
async fn the_live_registry_expands_names_and_lists_every_server() {
    let live = LiveRegistry {
        servers: Arc::new(RwLock::new(registry())),
    };
    assert_eq!(
        live.expand_permission_list(&names(&["gh", "jira", "unknown"]))
            .await,
        names(&["config-1", "db-1", "unknown"])
    );
    let tools = BTreeMap::from([(String::from("github"), names(&["search"]))]);
    assert_eq!(
        live.expand_tool_permissions(Some(&tools)).await,
        BTreeMap::from([(String::from("config-1"), names(&["search"]))])
    );
    assert_eq!(
        live.registry_server_ids().await,
        names(&["config-1", "db-1"])
    );
}

#[test]
fn the_view_expands_as_the_live_registry_does() {
    let servers = registry();
    let view = RegistryView { servers: &servers };
    assert_eq!(
        view.expand_permission_list(&names(&["github"])),
        names(&["config-1"])
    );
    assert_eq!(view.expand_tool_permissions(None), BTreeMap::new());
}
