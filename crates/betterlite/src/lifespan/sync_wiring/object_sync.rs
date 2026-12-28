use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_router::search_tool_routing::entry::SearchToolList;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use tokio::sync::Mutex as AsyncMutex;

use super::object_store::DatabaseObjectStore;
use crate::db_config_overlay::state::OverlayState;
use crate::db_object_sync::DbObjectSync;
use crate::db_object_sync::ports::DbObjectStore;
use crate::db_object_sync::prompts::Prompts;

pub struct ObjectSyncInputs<'inputs> {
    pub overlay: &'inputs Arc<AsyncMutex<OverlayState>>,
    pub environment: &'inputs Arc<AsyncMutex<BTreeMap<String, String>>>,
    pub agents: &'inputs Arc<AgentRegistry>,
    pub vector_stores: &'inputs Arc<VectorStores>,
    pub prompts: Prompts,
    pub search_tool_router: Option<Arc<SearchToolList>>,
    pub reconcile_lock: &'inputs ModelReconcileLock,
    // None when startup found no database, as LiteLLM's loaders skip without prisma_client
    pub store: Option<DatabaseObjectStore>,
}

#[must_use]
pub fn build_object_sync(inputs: ObjectSyncInputs<'_>) -> Arc<DbObjectSync> {
    let database = inputs
        .store
        .map(|store| -> Arc<dyn DbObjectStore> { Arc::new(store) });
    Arc::new(DbObjectSync {
        overlay: Arc::clone(inputs.overlay),
        environment: Arc::clone(inputs.environment),
        agents: Arc::clone(inputs.agents),
        vector_stores: Arc::clone(inputs.vector_stores),
        prompts: inputs.prompts,
        search_tool_router: inputs.search_tool_router,
        database,
        reconcile_lock: inputs.reconcile_lock.clone(),
    })
}
