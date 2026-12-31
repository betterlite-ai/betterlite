mod access;
mod pinning;
pub(super) mod review;
mod store;
pub(super) mod views;

use std::sync::Arc;

use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_redis::config_sync::publish::{PublishChange, redis_config_change_publisher};

use super::rest::tools::Ports;
use super::state::McpState;
use crate::state::ServerState;

struct Catalog {
    state: Arc<ServerState>,
    mcp: Arc<McpState>,
    publish: PublishChange<TableError>,
    tools: Option<Arc<Ports>>,
}

fn services(state: &Arc<ServerState>, mcp: &Arc<McpState>) -> Arc<Catalog> {
    // Discovery can be unavailable even when the database and registry are usable.
    let tools = mcp
        .upstream
        .as_ref()
        .ok()
        .and_then(|upstream| Ports::build(mcp, state, upstream))
        .map(Arc::new);
    Arc::new(Catalog {
        state: Arc::clone(state),
        mcp: Arc::clone(mcp),
        publish: redis_config_change_publisher(state.shared.redis.usage.clone()),
        tools,
    })
}
