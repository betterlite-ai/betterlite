use std::future::Future;

use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::agent_registry::AgentRegistryError;
use betterlite_config::sections::settings::SettingsStore;
use betterlite_server_mcp::proxy_config_state::supported_db_objects::should_load_db_object;
use thiserror::Error;

use super::DbObjectSync;
use super::ports::{DbObjectStore, DbObjectStoreError};
use super::prompts::load_prompts;
use super::search_tools::load::load_search_tools;
use super::vector_loaders::load_rows;
use super::{
    AGENTS, GUARDRAILS, MCP, PASS_THROUGH_ENDPOINTS, POLICIES, PROMPTS, SEARCH_TOOLS, TOOLS,
    VECTOR_STORE_INDEXES, VECTOR_STORES,
};

#[derive(Debug, Error)]
enum AgentsSyncError {
    #[error(transparent)]
    Database(#[from] DbObjectStoreError),
    // the registry error is larger than the store's, so it is boxed like ConfigBootError's step failure
    #[error(transparent)]
    Registry(#[from] Box<AgentRegistryError>),
}

// _init_non_llm_objects_in_db's object loaders, in LiteLLM's order, each one gated by its own supported_db_objects entry
pub(super) async fn sync_objects(
    sync: &DbObjectSync,
    db: &dyn DbObjectStore,
    general: &SettingsStore,
) {
    run_gated(general, GUARDRAILS, db.sync_guardrails_from_db()).await;
    run_gated(general, POLICIES, sync_policies(db)).await;
    let stores = load_rows(db.vector_stores_from_db(), &sync.vector_stores.stores);
    run_gated(general, VECTOR_STORES, stores).await;
    let indexes = load_rows(db.vector_indexes_from_db(), &sync.vector_stores.indexes);
    run_gated(general, VECTOR_STORE_INDEXES, indexes).await;
    run_gated(general, MCP, DbObjectSync::init_mcp_servers(db)).await;
    run_gated(general, AGENTS, sync_agents(sync, db)).await;
    run_gated(general, PASS_THROUGH_ENDPOINTS, sync_pass_through(db)).await;
    run_gated(general, PROMPTS, load_prompts(sync, db)).await;
    run_gated(general, SEARCH_TOOLS, load_search_tools(sync, db)).await;
    run_gated(general, TOOLS, sync_tool_policy(db)).await;
}

// building an async fn's future runs nothing, so a closed gate drops the loader without its read
async fn run_gated<F>(general: &SettingsStore, gate: &str, load: F)
where
    F: Future<Output = ()>,
{
    if should_load_db_object(general, gate) {
        load.await;
    }
}

// _init_policies_in_db: policies then attachments under one try, so a policy failure leaves the attachments unsynced
async fn sync_policies(db: &dyn DbObjectStore) {
    let policies = db.sync_policies_from_db().await;
    let outcome = match policies {
        Ok(()) => db.sync_attachments_from_db().await,
        Err(error) => Err(error),
    };
    match outcome {
        Ok(()) => tracing::debug!("Successfully synced policies and attachments from DB"),
        Err(error) => {
            tracing::error!(
                "litellm.proxy.proxy_server.py::ProxyConfig:_init_policies_in_db - {error}"
            );
        }
    }
}

// _init_agents_in_db: the read and the load share AGENT_RECONCILE_LOCK and one except, as LiteLLM's do
async fn sync_agents(sync: &DbObjectSync, db: &dyn DbObjectStore) {
    let _reconcile = sync.agents.reconcile().await;
    let outcome: Result<Vec<AgentResponse>, AgentsSyncError> =
        match db.get_all_agents_from_db().await {
            Ok(agents) => sync
                .agents
                .load_agents_from_db_and_config(None, Some(&agents))
                .map_err(|error| AgentsSyncError::from(Box::new(error))),
            Err(error) => Err(AgentsSyncError::from(error)),
        };
    if let Err(error) = outcome {
        tracing::error!("litellm.proxy.proxy_server.py::ProxyConfig:_init_agents_in_db - {error}");
    }
}

// _init_pass_through_endpoints_in_db has no except of its own, so a failure is logged here and the rest still load
async fn sync_pass_through(db: &dyn DbObjectStore) {
    if let Err(error) = db.initialize_pass_through().await {
        tracing::error!(
            "litellm.proxy.proxy_server.py::ProxyConfig:_init_pass_through_endpoints_in_db - {error}"
        );
    }
}

// _init_tool_policy_in_db
async fn sync_tool_policy(db: &dyn DbObjectStore) {
    match db.sync_tool_policy_from_db().await {
        Ok(()) => tracing::debug!("Successfully synced tool policy from DB"),
        Err(error) => {
            tracing::error!(
                "litellm.proxy.proxy_server.py::ProxyConfig:_init_tool_policy_in_db - {error}"
            );
        }
    }
}
