pub mod cache;
mod grants;
pub mod span_hooks;
pub mod store;
mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_server_mcp::mcp_toolsets_and_sessions::{ToolsetState, toolset_routes};

use self::cache::AuthToolsetCache;
use self::grants::Grants;
use self::span_hooks::span_effects;
use self::store::ToolsetStore;
use crate::state::ServerState;

pub(super) fn routes(state: &Arc<ServerState>) -> Router {
    let shared = &state.shared;
    let grants = Grants::new(state);
    toolset_routes(ToolsetState {
        database: shared.db.clone(),
        store: Arc::<ToolsetStore>::clone(&grants.store),
        cache: Arc::new(AuthToolsetCache {
            cache: Arc::clone(&shared.auth_cache),
        }),
        grants: Arc::new(grants),
        span: span_effects(state),
    })
}
