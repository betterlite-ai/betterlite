pub mod config;
pub mod public_servers;
pub mod servers;
mod tests;
pub mod tokens;

use std::sync::Arc;

use axum::Router;
use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_config::sso_identity_bridge::load_bridge_settings;
use betterlite_server_mcp::mcp::server_admin::ports::McpRegistryAdmin;
use betterlite_server_mcp::mcp::server_admin::{ServerAdmin, routes};
use betterlite_server_ops::server_registries::mcp::McpRegistry;

use self::config::LiveConfigStore;
use self::public_servers::RegistryPublicServers;
use self::servers::ServerRows;
use self::tokens::ServerTokenMaintenance;
use crate::app::mcp::state::McpState;
use crate::state::ServerState;

// B4721's five server write routes over the one MCP state and the live config the settings routes lock
pub fn router(mcp: &McpState, state: &ServerState) -> Router {
    let core = &mcp.core;
    let shared = &state.shared;
    let mutator: Arc<dyn McpRegistryAdmin> = Arc::<McpRegistry>::clone(&core.registry);
    let admin = ServerAdmin {
        database: shared.db.clone(),
        store: Arc::new(ServerRows {
            tables: core.credentials.clone(),
            caches: Arc::clone(&mcp.tokens.caches),
        }),
        registry: Arc::clone(&core.registry.servers),
        mutator,
        rules: PayloadRules::clone(&core.payload),
        sso: load_bridge_settings(&shared.environment),
        tokens: Arc::new(ServerTokenMaintenance {
            credentials: core.credentials.clone(),
            cipher: Arc::clone(&core.registry.parts.cipher),
            caches: Arc::clone(&mcp.tokens.caches),
        }),
        config: Arc::new(LiveConfigStore {
            config: Arc::clone(&shared.config_sync.live_config),
            // the LiteLLM_Config writer the settings routes save through, None exactly without a database
            database: shared
                .general_settings
                .state
                .database
                .as_ref()
                .map(|database| Arc::clone(&database.store)),
        }),
        public_servers: Arc::new(RegistryPublicServers {
            registry: Arc::clone(&core.registry.servers),
        }),
    };
    routes(admin)
}
