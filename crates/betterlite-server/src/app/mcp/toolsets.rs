pub mod cache;
mod grants;
pub mod span_hooks;
pub mod store;
mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_db::database_replica::availability::Availability;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::mcp_toolsets_and_sessions::{ToolsetState, toolset_routes};

use self::cache::AuthToolsetCache;
use self::grants::Grants;
use self::span_hooks::span_effects;
use self::store::ToolsetStore;
use crate::state::ServerState;

pub(super) fn routes(state: &Arc<ServerState>) -> Router {
    let shared = &state.shared;
    let store = ToolsetStore {
        db: shared.db.clone(),
        availability: Arc::new(Availability::default()),
        publish: redis_config_change_publisher(shared.redis.usage.clone()),
    };
    toolset_routes(ToolsetState {
        database: shared.db.clone(),
        store: Arc::new(store),
        cache: Arc::new(AuthToolsetCache {
            cache: Arc::clone(&shared.auth_cache),
        }),
        grants: Arc::new(Grants::new(state)),
        span: span_effects(state),
    })
}
