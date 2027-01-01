#![cfg(test)]

use std::sync::Arc;

use super::{HeldPublicServers, PublicMcpServers as _, PublicServersSource as _};
use crate::registry::lookup::ServerLookups as _;
use crate::registry::public_servers::PublicServers as _;
use crate::registry::servers::{RegistrySettings, ServerRegistry};
use crate::server_record::MCPServer;

fn settings(public_mcp_servers: &[&str]) -> RegistrySettings {
    RegistrySettings {
        public_mcp_servers: public_mcp_servers
            .iter()
            .map(|server_id| (*server_id).to_owned())
            .collect(),
        public_hub_strict: true,
        internal_ip_ranges: None,
    }
}

fn server(server_id: &str) -> MCPServer {
    let json = format!(
        r#"{{"server_id": "{server_id}", "name": "Name {server_id}", "transport": "http"}}"#
    );
    serde_json::from_str(&json).unwrap()
}

#[test]
fn public_list_reads_empty_when_unset() {
    let registry = ServerRegistry::new(settings(&[]), Vec::new(), Vec::new());
    assert!(registry.public_mcp_servers().is_empty());
}

#[test]
fn public_list_reads_configured_order() {
    let registry = ServerRegistry::new(
        settings(&["test-beta", "test-alpha"]),
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(
        registry.public_mcp_servers(),
        ["test-beta".to_owned(), "test-alpha".to_owned()].as_slice()
    );
}

#[test]
fn public_list_set_replaces_and_keeps_order() {
    let mut registry = ServerRegistry::new(settings(&["test-old"]), Vec::new(), Vec::new());
    registry.set_public_mcp_servers(vec![
        "test-beta".to_owned(),
        "test-alpha".to_owned(),
        "test-beta".to_owned(),
    ]);
    assert_eq!(
        registry.public_mcp_servers(),
        [
            "test-beta".to_owned(),
            "test-alpha".to_owned(),
            "test-beta".to_owned()
        ]
        .as_slice()
    );
}

#[test]
fn public_list_set_empty_clears() {
    let mut registry = ServerRegistry::new(settings(&["test-alpha"]), Vec::new(), Vec::new());
    registry.set_public_mcp_servers(Vec::new());
    assert!(registry.public_mcp_servers().is_empty());
}

fn private_server(server_id: &str) -> MCPServer {
    let mut record = server(server_id);
    record.fields.available_on_public_internet = false;
    record
}

fn swapped(seed: &[&str], records: Vec<MCPServer>) -> (ServerRegistry, Arc<HeldPublicServers>) {
    let source = Arc::new(HeldPublicServers::default());
    let registry = ServerRegistry::new(settings(seed), records, Vec::new())
        .with_public_source(Arc::<HeldPublicServers>::clone(&source));
    (registry, source)
}

#[test]
fn public_list_new_seeds_the_source_and_keeps_no_settings_copy() {
    let registry = ServerRegistry::new(settings(&["test-alpha"]), Vec::new(), Vec::new());
    assert_eq!(registry.public.current(), ["test-alpha"]);
    assert!(registry.settings.public_mcp_servers.is_empty());
    assert!(format!("{registry:?}").contains(r#"public_mcp_servers: ["test-alpha"]"#));
}

#[test]
fn public_list_swapped_source_replaces_the_seed() {
    let (registry, source) = swapped(&["test-seed"], Vec::new());
    assert!(registry.public_mcp_servers().is_empty());
    source.set(vec!["test-alpha".to_owned()]);
    assert_eq!(registry.public_mcp_servers(), ["test-alpha"]);
}

#[test]
fn public_list_set_writes_through_the_swapped_source() {
    let (mut registry, source) = swapped(&[], Vec::new());
    registry.set_public_mcp_servers(vec!["test-alpha".to_owned()]);
    assert_eq!(source.current(), ["test-alpha"]);
}

#[test]
fn public_list_source_change_reaches_every_reader_on_the_next_call() {
    let (registry, source) = swapped(&[], vec![private_server("test-config-a")]);
    let record = private_server("test-config-a");
    assert!(!registry.is_server_public("test-config-a", None));
    assert!(
        registry
            .public_servers(&registry.public_mcp_servers())
            .is_empty()
    );
    assert!(!registry.is_accessible_from_ip(&record, Some("8.8.8.8")));
    source.set(vec!["test-config-a".to_owned()]);
    assert!(registry.is_server_public("test-config-a", None));
    assert_eq!(
        registry
            .public_servers(&registry.public_mcp_servers())
            .len(),
        1
    );
    assert!(registry.is_accessible_from_ip(&record, Some("8.8.8.8")));
    source.set(Vec::new());
    assert!(!registry.is_server_public("test-config-a", None));
    assert!(!registry.is_accessible_from_ip(&record, Some("8.8.8.8")));
}

#[test]
fn public_list_set_reaches_is_public() {
    let mut registry =
        ServerRegistry::new(settings(&[]), vec![server("test-config-a")], Vec::new());
    assert!(!registry.is_server_public("test-config-a", None));
    registry.set_public_mcp_servers(vec!["test-config-a".to_owned()]);
    assert!(registry.is_server_public("test-config-a", None));
    registry.set_public_mcp_servers(Vec::new());
    assert!(!registry.is_server_public("test-config-a", None));
}
