mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_user_env_vars::error::UserEnvVarsError;
use betterlite_db::mcp_user_env_vars::postgres::{
    PostgresUserEnvVarsStore, postgres_user_env_vars_store,
};
use betterlite_db::mcp_user_env_vars::store::UserEnvVars;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::mcp::upstream_client::UpstreamClients;
use betterlite_server_mcp::mcp_user_env_routes::UserEnvRoutesState;
use betterlite_server_mcp::mcp_user_env_routes::ports::{UserEnvVarsCache, UserEnvVarsStore};
use betterlite_server_mcp::mcp_user_env_routes::router::routes as env_routes;

use super::Rows;
use crate::app::mcp::identity::Callers;
use crate::app::mcp::state::McpState;
use crate::routes::team_create::engine::fresh_cipher;
use crate::state::ServerState;

impl Rows {
    fn env_store(&self) -> Result<PostgresUserEnvVarsStore<'_>, McpTableError> {
        postgres_user_env_vars_store(
            self.credentials.stores.as_ref().map(RoutedStores::client),
            redis_config_change_publisher(None),
            fresh_cipher(&self.credentials.cipher.settings),
        )
    }
}

#[async_trait]
impl UserEnvVarsStore for Rows {
    async fn get_user_env_vars(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> Result<UserEnvVars, UserEnvVarsError> {
        self.env_store()?
            .get_user_env_vars(user_id, server_id)
            .await
    }

    async fn get_user_env_vars_bulk(
        &self,
        user_id: &str,
        server_ids: &[String],
    ) -> Result<BTreeMap<String, UserEnvVars>, UserEnvVarsError> {
        self.env_store()?
            .get_user_env_vars_bulk(user_id, server_ids)
            .await
    }

    async fn merge_user_env_vars(
        &self,
        user_id: &str,
        server_id: &str,
        updates: &UserEnvVars,
        allowed_names: &BTreeSet<String>,
    ) -> Result<UserEnvVars, UserEnvVarsError> {
        self.env_store()?
            .merge_user_env_vars(user_id, server_id, updates, allowed_names)
            .await
    }

    async fn delete_user_env_vars(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> Result<(), UserEnvVarsError> {
        self.env_store()?
            .delete_user_env_vars(user_id, server_id)
            .await
    }
}

// LiteLLM's invalidate_user_env_vars_cache over the one cache the gateway's tool calls read
struct EnvCache(Arc<UpstreamClients>);

impl UserEnvVarsCache for EnvCache {
    fn invalidate(&self, user_id: &str, server_id: &str) {
        self.0.environment.invalidate_user_env(user_id, server_id);
    }
}

pub(super) fn routes(
    mcp: &McpState,
    state: &ServerState,
    callers: &Callers,
    rows: &Arc<Rows>,
) -> Router {
    // Bootstrap reports a failed upstream build before the server can accept requests.
    let Ok(upstream) = &mcp.upstream else {
        return Router::new();
    };
    let shared = &state.shared;
    env_routes(UserEnvRoutesState {
        database: shared.db.clone(),
        store: Arc::<Rows>::clone(rows),
        cache: Arc::new(EnvCache(Arc::clone(&upstream.clients))),
        registry: Arc::clone(&shared.mcp_registry.servers),
        db_lookup: Arc::<Rows>::clone(rows),
        access: Arc::clone(&callers.server_access),
        sources: Arc::clone(&callers.sources),
        mode: state.config.sections.mcp_management_mode.mode,
        proxy_base_url: mcp.core.settings.proxy_base_url.clone(),
    })
}
