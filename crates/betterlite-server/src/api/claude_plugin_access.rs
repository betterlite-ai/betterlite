pub(crate) mod auth;
mod error;
mod flow;
mod store;
mod wire;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::claude_plugin_policy::{
    ClaudePluginPolicyError, DB_NOT_CONNECTED, require_database,
};
use betterlite_core::api::claude_plugin_read::PluginManifestFields;

use crate::api::claude_plugin_read::{ClaudePluginReadDecodeError, decode_claude_plugin_read};
use crate::state::ServerState;
use crate::state::shared::routed_stores;

use self::auth::MarketplaceKeyAuth;
use self::store::{ClaudePluginAccessStore, PostgresPluginAccessStore};

pub(crate) const MARKETPLACE_PATH: &str = "/claude-code/marketplace.json";

pub(crate) struct ClaudePluginAccessState {
    pub(crate) store: Option<Arc<dyn ClaudePluginAccessStore>>,
    pub(crate) key_auth: Arc<dyn MarketplaceKeyAuth>,
    pub(crate) limits: ApiLimits,
}

impl ClaudePluginAccessState {
    // _get_prisma_client runs before the key is authenticated, so an absent database answers first
    fn connected_store(&self) -> Result<Arc<dyn ClaudePluginAccessStore>, ClaudePluginPolicyError> {
        require_database(self.store.is_some())?;
        self.store
            .clone()
            .ok_or(ClaudePluginPolicyError::DatabaseNotConnected {
                message: DB_NOT_CONNECTED,
            })
    }
}

pub(crate) fn mount(state: ClaudePluginAccessState) -> Router {
    Router::new()
        .route(MARKETPLACE_PATH, get(flow::marketplace))
        .with_state(Arc::new(state))
}

pub(crate) fn database_store(state: &Arc<ServerState>) -> Option<Arc<dyn ClaudePluginAccessStore>> {
    let store: Arc<dyn ClaudePluginAccessStore> = Arc::new(PostgresPluginAccessStore {
        stores: routed_stores(state)?,
    });
    Some(store)
}

// json.loads(plugin.manifest_json or "{}") at get_marketplace: empty bytes are the empty manifest
pub fn decode_claude_plugin_access(
    bytes: &[u8],
    limits: &ApiLimits,
) -> Result<PluginManifestFields, ClaudePluginReadDecodeError> {
    let manifest_bytes = if bytes.is_empty() {
        b"{}".as_slice()
    } else {
        bytes
    };
    decode_claude_plugin_read(manifest_bytes, limits)
}
