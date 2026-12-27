#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_server_ops::server_registries::mcp::{McpRegistry, McpRegistryInputs};
use tokio_util::task::TaskTracker;

pub(crate) fn loaded_config(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap()
}

// one registry without a database, as the lifespan makes it before the database opens
pub(crate) fn mcp_registry(config: &Config) -> Arc<McpRegistry> {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let client = ProxiedClient::build(base_builder(), &policy, TransportLimits::DEFAULT).unwrap();
    let registry = McpRegistry::new(McpRegistryInputs {
        config,
        db: None,
        http: Arc::new(client),
        environment: &BTreeMap::new(),
        tasks: TaskTracker::new(),
    })
    .unwrap();
    Arc::new(registry)
}
