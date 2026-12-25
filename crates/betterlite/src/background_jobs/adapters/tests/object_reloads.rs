use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::search_tools::convert::tool::SearchTool as StoredSearchTool;
use betterlite_models::prompt_contracts::PromptManagementClient;
use betterlite_openai::api::vector_store_records::records::pydantic::LiteLlmManagedVectorStoreIndex;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::callbacks::PromptCallbackManager;
use betterlite_prompts::registry::prompt_endpoint_contracts::rows::PromptRow;
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_router::search_tool_routing::entry::SearchToolList;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use futures_util::FutureExt as _;
use tokio::sync::{Mutex as AsyncMutex, RwLock};

use super::super::object_reloads::ObjectReloads;
use super::support::{json_value, lock, overlay_with_general};
use crate::background_jobs::ports::DbObjectReloads as _;
use crate::config_boot::test_support::capture_logs;
use crate::db_object_sync::DbObjectSync;
use crate::db_object_sync::ports::{DbObjectStore, DbObjectStoreError};
use crate::db_object_sync::prompts::Prompts;

fn stored_tool() -> StoredSearchTool {
    serde_json::from_str(
        r#"{"search_tool_name":"db-tool","litellm_params":{"search_provider":"tavily"}}"#,
    )
    .expect("a stored search tool")
}

struct RecordingStore {
    tools: Vec<StoredSearchTool>,
    calls: StdMutex<Vec<&'static str>>,
}

impl RecordingStore {
    fn new(with_tool: bool) -> Self {
        let tools = if with_tool {
            vec![stored_tool()]
        } else {
            Vec::new()
        };
        Self {
            tools,
            calls: StdMutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<&'static str> {
        lock(&self.calls).clone()
    }
}

#[async_trait]
impl DbObjectStore for RecordingStore {
    async fn sync_guardrails_from_db(&self) {}

    async fn sync_policies_from_db(&self) -> Result<(), DbObjectStoreError> {
        Ok(())
    }

    async fn sync_attachments_from_db(&self) -> Result<(), DbObjectStoreError> {
        Ok(())
    }

    async fn vector_stores_from_db(
        &self,
    ) -> Result<Vec<LiteLlmManagedVectorStore>, DbObjectStoreError> {
        Ok(Vec::new())
    }

    async fn vector_indexes_from_db(
        &self,
    ) -> Result<Vec<LiteLlmManagedVectorStoreIndex>, DbObjectStoreError> {
        Ok(Vec::new())
    }

    async fn get_all_agents_from_db(&self) -> Result<Vec<AgentResponse>, DbObjectStoreError> {
        Ok(Vec::new())
    }

    async fn initialize_pass_through(&self) -> Result<(), DbObjectStoreError> {
        Ok(())
    }

    async fn get_all_prompts_from_db(&self) -> Result<Vec<PromptRow>, DbObjectStoreError> {
        Ok(Vec::new())
    }

    async fn get_all_search_tools_from_db(
        &self,
    ) -> Result<Vec<StoredSearchTool>, DbObjectStoreError> {
        lock(&self.calls).push("search_tools");
        Ok(self.tools.clone())
    }

    async fn sync_tool_policy_from_db(&self) -> Result<(), DbObjectStoreError> {
        Ok(())
    }

    async fn reload_beta_headers(&self) {}

    async fn reload_sso_settings(&self) {}

    async fn reload_cache_settings(&self) {}

    async fn reload_semantic_filter(&self) {}

    async fn reload_websearch_interception(&self) {}

    async fn reload_vault_config(&self) {}

    async fn reload_cyberark_config(&self) {}

    async fn get_config_param(&self, _name: &str) -> Result<Option<JsonValue>, DbObjectStoreError> {
        Ok(None)
    }
}

struct NoopCallbacks;

impl PromptCallbackManager for NoopCallbacks {
    fn add_litellm_callback(&mut self, _callback: &PromptManagementClient) {}

    fn remove_callback_from_all_lists(&mut self, _callback: &PromptManagementClient) {}
}

struct Fixture {
    sync: Arc<DbObjectSync>,
    store: Arc<RecordingStore>,
    router: Arc<SearchToolList>,
}

fn fixture(general: &JsonValue, with_tool: bool) -> Fixture {
    let router = Arc::new(SearchToolList::default());
    let store = Arc::new(RecordingStore::new(with_tool));
    let database: Arc<dyn DbObjectStore> = Arc::<RecordingStore>::clone(&store);
    let callbacks: Arc<AsyncMutex<dyn PromptCallbackManager + Send>> =
        Arc::new(AsyncMutex::new(NoopCallbacks));
    let sync = Arc::new(DbObjectSync {
        overlay: Arc::new(AsyncMutex::new(overlay_with_general(general))),
        environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
        agents: Arc::new(AgentRegistry::default()),
        vector_stores: Arc::new(VectorStores::default()),
        prompts: Prompts {
            registry: Arc::new(RwLock::new(InMemoryPromptRegistry::default())),
            callbacks,
        },
        search_tool_router: Some(Arc::clone(&router)),
        database: Some(database),
        reconcile_lock: ModelReconcileLock::default(),
    });
    Fixture {
        sync,
        store,
        router,
    }
}

#[tokio::test]
async fn search_tool_reloads_reach_the_db_object_sync() {
    let (logs, _guard) = capture_logs();
    let loaded = fixture(&json_value("{}"), true);
    let port = ObjectReloads::new(Arc::clone(&loaded.sync));
    port.reload_search_tools().await;
    assert_eq!(loaded.store.calls(), vec!["search_tools"]);
    assert_eq!(
        loaded.router.tool_names(),
        vec![Some(String::from("db-tool"))]
    );
    assert!(
        logs.contents()
            .contains("Successfully loaded 1 search tool(s) into router")
    );
}

#[tokio::test]
async fn a_closed_gate_skips_the_search_tool_reload() {
    let closed = fixture(&json_value(r#"{"supported_db_objects":[]}"#), true);
    let port = ObjectReloads::new(Arc::clone(&closed.sync));
    port.reload_search_tools().await;
    assert!(closed.store.calls().is_empty());
    assert!(closed.router.tool_names().is_empty());
}

#[tokio::test]
async fn mcp_reloads_reach_the_db_object_sync() {
    let (logs, _guard) = capture_logs();
    let open = fixture(&json_value("{}"), false);
    let open_port = ObjectReloads::new(Arc::clone(&open.sync));
    open_port.init_mcp_servers().await;
    let held = open.sync.overlay.lock().await;
    let mut reload = Box::pin(open_port.reload_mcp_servers());
    assert!(reload.as_mut().now_or_never().is_none());
    drop(held);
    reload.await;
    assert!(
        logs.contents()
            .contains("MCP module not available, skipping MCP server initialization")
    );
    assert_eq!(
        logs.contents().matches("MCP module not available").count(),
        1
    );
    assert!(open.store.calls().is_empty());
    let closed = fixture(&json_value(r#"{"supported_db_objects":[]}"#), false);
    let closed_port = ObjectReloads::new(Arc::clone(&closed.sync));
    closed_port.init_mcp_servers().await;
    closed_port.reload_mcp_servers().await;
    assert_eq!(
        logs.contents().matches("MCP module not available").count(),
        1
    );
    assert!(closed.store.calls().is_empty());
}
