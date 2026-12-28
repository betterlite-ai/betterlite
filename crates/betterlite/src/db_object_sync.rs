use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_config::sections::settings::SettingsStore;
use betterlite_router::search_tool_routing::entry::SearchToolList;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_mcp::proxy_config_state::supported_db_objects::should_load_db_object;
use betterlite_server_mcp::search_tool_refresh::{RouterSearchRefresh, SearchRefreshError};
use betterlite_server_mcp::search_tool_routes::state::PortFuture;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use betterlite_server_ops::{
    db_settings_reload::SettingsReloadError,
    search_settings_routes::{decode::SearchKind, reload::SearchReload},
};
use tokio::sync::Mutex;

use self::objects::sync_objects;
use self::ports::DbObjectStore;
use self::prompts::Prompts;
use self::search_tools::load::load_search_tools;
use self::settings::{apply_safe_overrides, sync_settings};
use crate::db_config_overlay::state::OverlayState;

pub mod mcp;
pub mod object_rows;
pub mod ports;
pub mod prompts;
pub mod search_tools;
pub mod settings_reloads;

mod json;
mod objects;
mod settings;
mod tests;
mod vector_loaders;

const GUARDRAILS: &str = "guardrails";
const POLICIES: &str = "policies";
const VECTOR_STORES: &str = "vector_stores";
const VECTOR_STORE_INDEXES: &str = "vector_store_indexes";
const MCP: &str = "mcp";
const AGENTS: &str = "agents";
const PASS_THROUGH_ENDPOINTS: &str = "pass_through_endpoints";
const PROMPTS: &str = "prompts";
const SEARCH_TOOLS: &str = "search_tools";
const TOOLS: &str = "tools";
const ANTHROPIC_BETA_HEADERS: &str = "anthropic_beta_headers";
const SSO_SETTINGS: &str = "sso_settings";
const CACHE_SETTINGS: &str = "cache_settings";
const SEMANTIC_FILTER_SETTINGS: &str = "semantic_filter_settings";
const WEBSEARCH_SETTINGS: &str = "websearch_interception_settings";
const CONFIG_OVERRIDES: &str = "config_overrides";

// LiteLLM hangs these registries on the proxy object and takes prisma_client per call; here they arrive already shared
pub struct DbObjectSync {
    pub overlay: Arc<Mutex<OverlayState>>,
    pub environment: Arc<Mutex<BTreeMap<String, String>>>,
    pub agents: Arc<AgentRegistry>,
    pub vector_stores: Arc<VectorStores>,
    pub prompts: Prompts,
    pub search_tool_router: Option<Arc<SearchToolList>>,
    // Scheduled reloads take no arguments, so this store holds their rows and the MCP registry from config boot
    pub database: Option<Arc<dyn DbObjectStore>>,
    pub reconcile_lock: ModelReconcileLock,
}

impl DbObjectSync {
    // _init_non_llm_objects_in_db: each loader runs only when supported_db_objects allows its kind
    pub async fn sync_non_llm_objects(&self, db: &dyn DbObjectStore) {
        let general = general_settings(self.overlay.as_ref()).await;
        sync_objects(self, db, &general).await;
        sync_settings(db, &general).await;
        apply_safe_overrides(self, db).await;
    }

    async fn gated_store(&self, kind: &str) -> Option<&dyn DbObjectStore> {
        let general = general_settings(self.overlay.as_ref()).await;
        if !should_load_db_object(&general, kind) {
            return None;
        }
        self.database.as_deref()
    }

    pub async fn init_mcp_servers_from_db(&self) {
        if let Some(db) = self.gated_store(MCP).await {
            Self::init_mcp_servers(db).await;
        }
    }

    async fn init_mcp_servers(db: &dyn DbObjectStore) {
        let Some(mcp) = db.mcp() else {
            tracing::debug!("MCP module not available, skipping MCP server initialization");
            return;
        };
        if let Err(error) = mcp.backfill_flows().await {
            tracing::error!(
                "litellm.proxy.proxy_server.py::ProxyConfig:_init_mcp_servers_in_db backfill - {error}"
            );
        }
        if let Err(error) = mcp.heal_issuers().await {
            tracing::error!(
                "litellm.proxy.proxy_server.py::ProxyConfig:_init_mcp_servers_in_db issuer stamp backfill - {error}"
            );
        }
        if let Err(error) = mcp.reload().await {
            tracing::error!(
                "litellm.proxy.proxy_server.py::ProxyConfig:_init_mcp_servers_in_db - {error}"
            );
        }
    }

    // The timer retries discovery but must never repeat the startup writes.
    pub async fn reload_mcp_servers_from_db(&self) {
        let Some(mcp) = self.gated_store(MCP).await.and_then(DbObjectStore::mcp) else {
            return;
        };
        if let Err(error) = mcp.reload().await {
            tracing::error!(
                "litellm.proxy.proxy_server.py::ProxyConfig:reload_mcp_servers_from_db - {error}"
            );
        }
    }

    // gated like startup, a no-op without a database, and serialized because the body is a read-modify-write of one list
    pub async fn reload_search_tools_from_db(&self) {
        let Some(database) = self.gated_store(SEARCH_TOOLS).await else {
            return;
        };
        let _reconcile = self.reconcile_lock.lock().await;
        load_search_tools(self, database).await;
    }
}

async fn general_settings(overlay: &Mutex<OverlayState>) -> SettingsStore {
    let state = overlay.lock().await;
    let live = state.live_config();
    let config = live.lock().await;
    let settings = config.general_settings.clone();
    drop(config);
    drop(state);
    settings
}

// B10013's port stands for reload_search_tools_from_db, which logs its own failures, so a completed load is a refresh that succeeded
impl RouterSearchRefresh for DbObjectSync {
    fn refresh(&self) -> PortFuture<'_, (), SearchRefreshError> {
        Box::pin(async move {
            self.reload_search_tools_from_db().await;
            Ok(())
        })
    }
}

// An explicit PATCH reloads just the saved kind. Only periodic discovery consults supported_db_objects.
#[async_trait]
impl SearchReload for DbObjectSync {
    async fn reload(&self, kind: SearchKind) -> Result<(), SettingsReloadError> {
        if let Some(db) = &self.database {
            match kind {
                SearchKind::Semantic => db.reload_semantic_filter().await,
                SearchKind::WebSearch => db.reload_websearch_interception().await,
                SearchKind::ToolSearch => (),
            }
        }
        Ok(())
    }
}
