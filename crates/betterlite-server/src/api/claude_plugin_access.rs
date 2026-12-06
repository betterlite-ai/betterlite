mod auth;
mod error;
mod flow;
mod store;
mod wire;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use betterlite_core::api::api_boundaries::{ApiBoundariesInput, ApiLimits, JsonBoundary};
use betterlite_core::api::claude_plugin_policy::{
    ClaudePluginPolicyError, DB_NOT_CONNECTED, require_database,
};
use betterlite_core::api::claude_plugin_read::PluginManifestFields;
use betterlite_core::api::claude_plugin_read::error::PluginManifestError;
use betterlite_models::decisions::Json;
use thiserror::Error;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

use self::auth::{MarketplaceKeyAuth, production_key_auth};
use self::store::{ClaudePluginAccessStore, PostgresPluginAccessStore};

pub(crate) const MARKETPLACE_PATH: &str = "/claude-code/marketplace.json";

pub(crate) struct ClaudePluginAccessState {
    pub(crate) store: Option<Arc<dyn ClaudePluginAccessStore>>,
    pub(crate) key_auth: Arc<dyn MarketplaceKeyAuth>,
    pub(crate) limits: ApiLimits,
}

#[derive(Debug, Error)]
pub enum ClaudePluginAccessDecodeError {
    #[error("the stored plugin manifest is {observed} bytes; the maximum is {limit}")]
    TooLarge { observed: usize, limit: usize },
    #[error("the stored plugin manifest is not valid JSON")]
    Invalid {
        #[source]
        source: serde_json::Error,
    },
    #[error(transparent)]
    Shape(#[from] PluginManifestError),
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
    let store: Arc<dyn ClaudePluginAccessStore> =
        Arc::new(PostgresPluginAccessStore::new(cli_writer_store(state)?));
    Some(store)
}

pub(crate) fn marketplace_key_auth(state: &Arc<ServerState>) -> Arc<dyn MarketplaceKeyAuth> {
    production_key_auth(state)
}

// json.loads(plugin.manifest_json or "{}") at get_marketplace: empty bytes are the empty manifest
pub fn decode_claude_plugin_access(
    bytes: &[u8],
    limits: &ApiLimits,
) -> Result<PluginManifestFields, ClaudePluginAccessDecodeError> {
    let observed = bytes.len();
    let bytes = if observed == 0 {
        b"{}".as_slice()
    } else {
        bytes
    };
    let boundary = ApiBoundariesInput::Json(JsonBoundary {
        known_bytes: bytes.len(),
    });
    if limits.check(boundary).is_err() {
        return Err(ClaudePluginAccessDecodeError::TooLarge {
            observed,
            limit: limits.max_json_bytes,
        });
    }
    let manifest: Json = serde_json::from_slice(bytes)
        .map_err(|source| ClaudePluginAccessDecodeError::Invalid { source })?;
    Ok(PluginManifestFields::from_manifest(manifest)?)
}
