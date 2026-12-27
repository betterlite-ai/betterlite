mod config;
pub mod public_servers;
mod store;
mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_config::sso_identity_bridge::load_bridge_settings;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::mcp::server_admin::{ServerAdmin, routes as admin_routes};
use betterlite_server_ops::server_registries::mcp::McpRegistry;

use self::config::ProxyConfig;
use self::public_servers::RegistryPublicServers;
use self::store::Store;
use super::state::McpState;
use crate::state::shared::Shared;

pub(super) fn routes(shared: &Shared, mcp: &McpState) -> Router {
    let registry = &shared.mcp_registry;
    let store = Arc::new(Store {
        credentials: Arc::clone(&mcp.tokens.credentials),
        caches: Arc::clone(&mcp.tokens.caches),
        publish: redis_config_change_publisher(shared.redis.usage.clone()),
    });
    admin_routes(ServerAdmin {
        database: shared.db.clone(),
        store: Arc::<Store>::clone(&store),
        registry: Arc::clone(&registry.servers),
        mutator: Arc::<McpRegistry>::clone(registry),
        rules: mcp.core.payload.as_ref().clone(),
        sso: load_bridge_settings(&shared.environment),
        tokens: store,
        config: Arc::new(ProxyConfig {
            proxy: Arc::clone(&shared.proxy_config),
            live: Arc::clone(&shared.config_sync.live_config),
            overlay: Arc::clone(&shared.config_sync.config_overlay),
            database: shared.general_settings.state.database.clone(),
        }),
        public_servers: Arc::new(RegistryPublicServers {
            registry: Arc::clone(&registry.servers),
        }),
    })
}
