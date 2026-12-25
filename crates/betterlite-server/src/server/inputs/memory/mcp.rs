use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_http::proxy::ProxiedClient;
use betterlite_server_ops::server_registries::mcp::{McpRegistry, McpRegistryInputs};
use tokio_util::task::TaskTracker;

use super::InMemoryError;

// the one MCP registry start makes, here over an empty config with no database
pub(super) fn memory_mcp(client: &ProxiedClient) -> Result<Arc<McpRegistry>, InMemoryError> {
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load("{}")
    .map_err(|source| InMemoryError::Config(Box::new(source)))?;
    let registry = McpRegistry::new(McpRegistryInputs {
        config: &config,
        db: None,
        http: Arc::new(client.clone()),
        environment: &lookup,
        tasks: TaskTracker::new(),
    })
    .map_err(|source| InMemoryError::McpRegistry(Box::new(source)))?;
    Ok(Arc::new(registry))
}
