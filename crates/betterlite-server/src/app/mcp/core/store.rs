mod tests;

use std::sync::Arc;

use betterlite_server_ops::server_registries::mcp::McpRegistry;

use crate::state::shared::{Shared, shared_stores};

pub(super) fn registry(shared: &Shared) -> Arc<McpRegistry> {
    let registry = &shared.mcp_registry;
    // A server assembled without the lifespan can supply stores directly on Shared. DCR and reloads share one slot.
    if registry.parts.database.get().is_none()
        && let Some(stores) = shared_stores(shared)
        && let Err(error) = registry.attach_database(stores)
    {
        tracing::warn!(%error, "Keeping the MCP registry's existing database");
    }
    Arc::clone(registry)
}
