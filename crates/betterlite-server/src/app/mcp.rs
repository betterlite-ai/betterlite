pub mod catalog;
pub mod core;
pub mod gateway_sessions;
pub mod identity;
pub mod llm_tools;
pub mod oauth_browser;
pub mod oauth_flows;
pub mod oauth_routes;
pub mod python_tools;
pub mod rest;
pub mod server_admin;
pub mod state;
pub mod tokens;
pub mod toolsets;
pub mod transport;
pub mod upstream;
pub mod user_routes;

use std::sync::Arc;

use axum::Router;
use betterlite_cache::backend::CacheResult;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::outbound_credentials::PER_USER_TOKEN_KEY_PREFIX;

use self::state::McpState;
use crate::routes::mcp_byok_consent;
use crate::routing::routing_value_store::wall_clock;
use crate::server::inputs::StartupOutputs;
use crate::server::shared_state::CACHE_MAX_SIZE_PER_ITEM_KIB;
use crate::state::ServerState;

pub(crate) fn token_cache_memory(startup: &StartupOutputs) -> CacheResult<Arc<LocalMemoryOps>> {
    // Redis peers already evict this partition through the auth subscriber.
    if startup.redis.usage.is_some() {
        let auth = &startup.auth_cache;
        return Ok(Arc::clone(
            auth.in_memory_cache_for(PER_USER_TOKEN_KEY_PREFIX),
        ));
    }
    LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock()).map(Arc::new)
}

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    // the keyed MCP mounts merge here, over the one state this builds first
    let mcp = McpState::shared(state);
    router
        .merge(server_admin::routes(&state.shared, &mcp))
        .merge(rest::router(&mcp, state))
        .merge(toolsets::routes(state))
        .merge(user_routes::routes(&mcp, state))
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    drop(McpState::shared(state));
    // the consent page is unauthenticated on the GET and checks the UI cookie itself on the POST, so it sits outside the auth layers
    router.merge(mcp_byok_consent::routes(state))
}

pub async fn start(state: &Arc<ServerState>) {
    let mcp = McpState::shared(state);
    let registry = &mcp.core.registry;
    let servers: Vec<MCPServer> = registry
        .servers
        .read()
        .await
        .get_registry()
        .into_iter()
        .cloned()
        .collect();
    // Registration decides which servers have deferred slots. Priming joins any discovery already in flight.
    registry.slots.prime(&servers);
}
