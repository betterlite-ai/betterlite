use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::key_user_writes::retry::WriteClock;
use betterlite_db::search_tools::convert::tool::SearchTool;
use betterlite_db::tool_spend::RetryPause;
use betterlite_openai::api::vector_store_records::records::pydantic::LiteLlmManagedVectorStoreIndex;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;
use betterlite_prompts::registry::prompt_endpoint_contracts::rows::PromptRow;
use betterlite_server_ops::cache_settings_update::manager::{CacheReinit, CacheSettingsManager};
use betterlite_server_ops::hooks::mcp_semantic_filter::SemanticFilterRuntime;
use betterlite_server_ops::periodic_reloads::sources::ReloadSources;
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;
use betterlite_server_ops::server_registries::PassThroughState;
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use tokio::sync::Mutex as AsyncMutex;

use super::values::SyncValues;
use crate::db_config_overlay::route_installer::PassThroughLoad;
use crate::db_config_overlay::runtime_sink::ProxyLoggingFailureSink;
use crate::db_config_overlay::state::OverlayState;
use crate::db_object_sync::mcp::McpDatabase;
use crate::db_object_sync::object_rows::DatabaseObjectRows;
use crate::db_object_sync::object_rows::vector_rows::vector_rows_from_db;
use crate::db_object_sync::ports::{DbObjectStore, DbObjectStoreError, McpSync};
use crate::db_object_sync::settings_reloads::secret_manager::SelectingSecretManager;
use crate::db_object_sync::settings_reloads::semantic_filter::SemanticFilterSlotReload;
use crate::db_object_sync::settings_reloads::websearch::WebsearchCallbacks;
use crate::db_object_sync::settings_reloads::{
    DatabaseSettingsReloads, DatabaseSettingsReloadsParts,
};
use crate::deployment_sync::config_params::CachedConfigParams;
use crate::deployment_sync::ports::DatabaseHandle;

// The object loaders, the settings reloads, the pass-through load and the cached param read, each behind its own crate
pub struct DatabaseObjectStore {
    pub mcp: McpDatabase,
    pub rows: DatabaseObjectRows,
    pub reloads: DatabaseSettingsReloads<LocalMemoryOps>,
    pub pass_through: PassThroughLoad,
    pub config_params: Arc<CachedConfigParams>,
}

// each future is boxed so the loaders' async chains stay out of this layout and under rustc's query depth limit
#[async_trait]
impl DbObjectStore for DatabaseObjectStore {
    fn mcp(&self) -> Option<&dyn McpSync> {
        Some(&self.mcp)
    }

    async fn sync_guardrails_from_db(&self) {
        Box::pin(self.rows.sync_guardrails_from_db()).await;
    }

    async fn sync_policies_from_db(&self) -> Result<(), DbObjectStoreError> {
        Box::pin(self.rows.sync_policies_from_db()).await
    }

    async fn sync_attachments_from_db(&self) -> Result<(), DbObjectStoreError> {
        Box::pin(self.rows.sync_attachments_from_db()).await
    }

    async fn vector_stores_from_db(
        &self,
    ) -> Result<Vec<LiteLlmManagedVectorStore>, DbObjectStoreError> {
        Box::pin(vector_rows_from_db(&self.rows)).await
    }

    async fn vector_indexes_from_db(
        &self,
    ) -> Result<Vec<LiteLlmManagedVectorStoreIndex>, DbObjectStoreError> {
        Box::pin(vector_rows_from_db(&self.rows)).await
    }

    async fn get_all_agents_from_db(&self) -> Result<Vec<AgentResponse>, DbObjectStoreError> {
        Box::pin(self.rows.get_all_agents_from_db()).await
    }

    async fn initialize_pass_through(&self) -> Result<(), DbObjectStoreError> {
        Box::pin(self.pass_through.initialize_pass_through()).await
    }

    async fn get_all_prompts_from_db(&self) -> Result<Vec<PromptRow>, DbObjectStoreError> {
        Box::pin(self.rows.get_all_prompts_from_db()).await
    }

    async fn get_all_search_tools_from_db(&self) -> Result<Vec<SearchTool>, DbObjectStoreError> {
        Box::pin(self.rows.get_all_search_tools_from_db()).await
    }

    async fn sync_tool_policy_from_db(&self) -> Result<(), DbObjectStoreError> {
        Box::pin(self.rows.sync_tool_policy_from_db()).await
    }

    async fn reload_beta_headers(&self) {
        Box::pin(self.reloads.reload_beta_headers()).await;
    }

    async fn reload_sso_settings(&self) {
        Box::pin(self.reloads.reload_sso_settings()).await;
    }

    async fn reload_cache_settings(&self) {
        Box::pin(self.reloads.reload_cache_settings()).await;
    }

    async fn reload_semantic_filter(&self) {
        Box::pin(self.reloads.reload_semantic_filter()).await;
    }

    async fn reload_websearch_interception(&self) {
        Box::pin(self.reloads.reload_websearch_interception()).await;
    }

    async fn reload_vault_config(&self) {
        Box::pin(self.reloads.reload_vault_config()).await;
    }

    async fn reload_cyberark_config(&self) {
        Box::pin(self.reloads.reload_cyberark_config()).await;
    }

    async fn get_config_param(&self, name: &str) -> Result<Option<JsonValue>, DbObjectStoreError> {
        Box::pin(self.config_params.get_config_param(name)).await
    }
}

// What only the settings reloads take; the cache, cipher, warnings and environment come from the shared values
pub struct ReloadInputs {
    pub periodic_reloads: Arc<PeriodicReloads>,
    pub reload_sources: ReloadSources,
    pub cache_settings: Arc<CacheSettingsManager>,
    pub cache_reinit: Arc<dyn CacheReinit>,
    pub selection: SelectingSecretManager,
    pub clock: Arc<dyn WriteClock>,
    pub pause: Arc<dyn RetryPause>,
    pub failures: Arc<ProxyLoggingFailureSink>,
    pub websearch: Arc<WebsearchCallbacks>,
    pub semantic_filter: Arc<SemanticFilterSlotReload>,
    pub semantic_filter_router: Option<Arc<dyn SemanticFilterRuntime>>,
}

pub struct StoreInputs<'inputs> {
    pub mcp: Arc<McpRegistry>,
    pub values: &'inputs SyncValues,
    pub database: &'inputs DatabaseHandle,
    pub overlay: &'inputs Arc<AsyncMutex<OverlayState>>,
    pub environment: &'inputs Arc<AsyncMutex<BTreeMap<String, String>>>,
    pub pass_through: &'inputs Arc<PassThroughState>,
    pub config_params: &'inputs Arc<CachedConfigParams>,
    pub rows: DatabaseObjectRows,
    pub reloads: ReloadInputs,
}

// The reloads evict from the same DualCache the deployment sync's params read, so an evict reaches its next read
#[must_use]
pub fn settings_reloads(
    values: &SyncValues,
    database: &DatabaseHandle,
    environment: &Arc<AsyncMutex<BTreeMap<String, String>>>,
    inputs: ReloadInputs,
) -> DatabaseSettingsReloads<LocalMemoryOps> {
    DatabaseSettingsReloads::new(DatabaseSettingsReloadsParts {
        handle: database.clone(),
        periodic_reloads: inputs.periodic_reloads,
        reload_sources: inputs.reload_sources,
        cache_settings: inputs.cache_settings,
        cache_reinit: inputs.cache_reinit,
        cipher: Arc::clone(&values.cipher),
        warnings: Arc::clone(&values.warnings),
        config_cache: Arc::clone(&values.config_cache),
        config_ttl_seconds: values.config_ttl_seconds,
        environment: Arc::clone(environment),
        selection: inputs.selection,
        clock: inputs.clock,
        pause: inputs.pause,
        failures: inputs.failures,
        websearch: inputs.websearch,
        semantic_filter: inputs.semantic_filter,
        semantic_filter_router: inputs.semantic_filter_router,
        tracebacks: values.tracebacks.clone(),
    })
}

#[must_use]
pub fn object_store(inputs: StoreInputs<'_>) -> DatabaseObjectStore {
    let reloads = settings_reloads(
        inputs.values,
        inputs.database,
        inputs.environment,
        inputs.reloads,
    );
    DatabaseObjectStore {
        mcp: McpDatabase {
            registry: inputs.mcp,
            store: Arc::clone(&inputs.database.store),
        },
        rows: inputs.rows,
        reloads,
        pass_through: PassThroughLoad {
            state: Arc::clone(inputs.pass_through),
            overlay: Arc::clone(inputs.overlay),
            environment: Arc::clone(inputs.environment),
        },
        config_params: Arc::clone(inputs.config_params),
    }
}
