#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::public_list::{PublicMcpServers as _, PublicServersSource as _};
use betterlite_mcp::registry::public_servers::PublicServers as _;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_record::MCPServer;
use rstest::rstest;

use super::OverridePublicServers;
use crate::config_overlay_port::runtime_overrides::RuntimeOverrides;

fn source(startup: &[&str]) -> OverridePublicServers {
    OverridePublicServers {
        overrides: Arc::new(RuntimeOverrides::default()),
        startup: startup.iter().copied().map(String::from).collect(),
    }
}

fn stored(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

#[test]
fn without_a_row_the_startup_list_answers() {
    assert_eq!(source(&["docs"]).current(), ["docs"]);
}

#[rstest]
#[case::list(r#"["github", "docs"]"#, &["github", "docs"])]
#[case::empty("[]", &[])]
#[case::null("null", &[])]
#[case::not_a_list(r#""docs""#, &["startup"])]
#[case::not_strings("[1]", &["startup"])]
fn a_stored_row_answers_the_next_read(#[case] text: &str, #[case] expected: &[&str]) {
    let public = source(&["startup"]);
    public.overrides.set("public_mcp_servers", stored(text));
    assert_eq!(public.current(), expected);
}

#[test]
fn set_writes_the_store_the_next_read_sees() {
    let public = source(&["startup"]);
    public.set(vec![String::from("github"), String::from("docs")]);
    assert_eq!(
        public.overrides.get("public_mcp_servers"),
        Some(stored(r#"["github", "docs"]"#))
    );
    assert_eq!(public.current(), ["github", "docs"]);
}

#[test]
fn a_registry_over_the_store_reads_a_stored_row_on_the_next_call() {
    let mut record: MCPServer =
        serde_json::from_str(r#"{"server_id":"docs","name":"Docs","transport":"http"}"#).unwrap();
    record.fields.available_on_public_internet = false;
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: true,
        internal_ip_ranges: None,
    };
    let public = source(&[]);
    let overrides = Arc::clone(&public.overrides);
    let mut registry = ServerRegistry::new(settings, vec![record.clone()], Vec::new())
        .with_public_source(Arc::new(public));
    assert!(!registry.is_server_public("docs", None));
    assert!(!registry.is_accessible_from_ip(&record, Some("8.8.8.8")));
    overrides.set("public_mcp_servers", stored(r#"["docs"]"#));
    assert!(registry.is_server_public("docs", None));
    assert_eq!(registry.public_servers().len(), 1);
    assert!(registry.is_accessible_from_ip(&record, Some("8.8.8.8")));
    registry.set_public_mcp_servers(Vec::new());
    assert_eq!(overrides.get("public_mcp_servers"), Some(stored("[]")));
    assert!(!registry.is_accessible_from_ip(&record, Some("8.8.8.8")));
}
