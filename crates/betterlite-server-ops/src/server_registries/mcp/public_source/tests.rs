#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::public_list::{PublicMcpServers as _, PublicServersSource as _};
use betterlite_mcp::registry::public_servers::PublicServers as _;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_record::MCPServer;
use rstest::rstest;
use tokio_util::task::TaskTracker;

use super::OverridePublicServers;
use crate::config_overlay_port::runtime_overrides::RuntimeOverrides;
use crate::server_registries::mcp::{McpRegistry, McpRegistryInputs};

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
    assert_eq!(
        registry
            .public_servers(&registry.public_mcp_servers())
            .len(),
        1
    );
    assert!(registry.is_accessible_from_ip(&record, Some("8.8.8.8")));
    registry.set_public_mcp_servers(Vec::new());
    assert_eq!(overrides.get("public_mcp_servers"), Some(stored("[]")));
    assert!(!registry.is_accessible_from_ip(&record, Some("8.8.8.8")));
}

fn listing_docs() -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("litellm_settings:\n  public_mcp_servers: [docs]\n")
    .unwrap()
}

fn inputs<'inputs>(
    config: &'inputs Config,
    environment: &'inputs BTreeMap<String, String>,
) -> McpRegistryInputs<'inputs, BTreeMap<String, String>> {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    McpRegistryInputs {
        config,
        db: None,
        http: Arc::new(
            ProxiedClient::build(base_builder(), &policy, TransportLimits::DEFAULT).unwrap(),
        ),
        environment,
        tasks: TaskTracker::new(),
    }
}

#[tokio::test]
async fn over_store_starts_from_the_config_list_and_shares_the_store() {
    let config = listing_docs();
    let environment = BTreeMap::new();
    let overrides = Arc::new(RuntimeOverrides::default());
    let registry =
        McpRegistry::over_store(inputs(&config, &environment), Arc::clone(&overrides)).unwrap();
    let servers = &registry.servers;
    assert_eq!(servers.read().await.public_mcp_servers(), ["docs"]);
    overrides.set("public_mcp_servers", stored(r#"["github"]"#));
    assert_eq!(servers.read().await.public_mcp_servers(), ["github"]);
    servers.write().await.set_public_mcp_servers(Vec::new());
    assert_eq!(overrides.get("public_mcp_servers"), Some(stored("[]")));
}

#[tokio::test]
async fn new_holds_the_config_list_without_a_store() {
    let config = listing_docs();
    let environment = BTreeMap::new();
    let registry = McpRegistry::new(inputs(&config, &environment)).unwrap();
    let mut servers = registry.servers.write().await;
    assert_eq!(servers.public_mcp_servers(), ["docs"]);
    servers.set_public_mcp_servers(vec![String::from("github")]);
    assert_eq!(servers.public_mcp_servers(), ["github"]);
}
