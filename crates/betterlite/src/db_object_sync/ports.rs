use std::error::Error as StdError;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::search_tools::convert::tool::SearchTool as StoredSearchTool;
use betterlite_openai::api::vector_store_records::records::pydantic::LiteLlmManagedVectorStoreIndex;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;
use betterlite_prompts::registry::prompt_endpoint_contracts::rows::PromptRow;
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use thiserror::Error;

#[derive(Debug, Error)]
#[error("{source}")]
pub struct DbObjectStoreError {
    #[source]
    pub source: Box<dyn StdError + Send + Sync>,
}

#[async_trait]
pub trait McpSync: Send + Sync {
    fn registry(&self) -> &Arc<McpRegistry>;

    async fn backfill_flows(&self) -> Result<(), DbObjectStoreError>;

    async fn heal_issuers(&self) -> Result<(), DbObjectStoreError>;

    async fn reload(&self) -> Result<(), DbObjectStoreError> {
        self.registry()
            .reload_servers_from_database()
            .await
            .map_err(|source| DbObjectStoreError {
                source: Box::new(source),
            })
    }
}

// The components behind each loader live in their own crates, so the sync reaches them through one store the wiring task builds
#[async_trait]
pub trait DbObjectStore: Send + Sync {
    // A partial store may have no MCP tables. The lifespan always installs the registry on its Postgres store.
    fn mcp(&self) -> Option<&dyn McpSync> {
        None
    }

    // B3683's poll_database logs its own read and row failures
    async fn sync_guardrails_from_db(&self);

    async fn sync_policies_from_db(&self) -> Result<(), DbObjectStoreError>;

    async fn sync_attachments_from_db(&self) -> Result<(), DbObjectStoreError>;

    // B1062's _get_vector_stores_from_db and _get_vector_store_indexes_from_db over B726's repository
    async fn vector_stores_from_db(
        &self,
    ) -> Result<Vec<LiteLlmManagedVectorStore>, DbObjectStoreError>;

    async fn vector_indexes_from_db(
        &self,
    ) -> Result<Vec<LiteLlmManagedVectorStoreIndex>, DbObjectStoreError>;

    async fn get_all_agents_from_db(&self) -> Result<Vec<AgentResponse>, DbObjectStoreError>;

    // B8520's initialize_pass_through_endpoints_in_db, into B8614's route table
    async fn initialize_pass_through(&self) -> Result<(), DbObjectStoreError>;

    async fn get_all_prompts_from_db(&self) -> Result<Vec<PromptRow>, DbObjectStoreError>;

    async fn get_all_search_tools_from_db(
        &self,
    ) -> Result<Vec<StoredSearchTool>, DbObjectStoreError>;

    async fn sync_tool_policy_from_db(&self) -> Result<(), DbObjectStoreError>;

    // B8385's beta header reload logs its own failures
    async fn reload_beta_headers(&self);

    // B8383's settings reloads log their own failures
    async fn reload_sso_settings(&self);

    async fn reload_cache_settings(&self);

    async fn reload_semantic_filter(&self);

    async fn reload_websearch_interception(&self);

    async fn reload_vault_config(&self);

    async fn reload_cyberark_config(&self);

    // B8397's get_config_param, also read by the ungated safe litellm_settings overrides
    async fn get_config_param(&self, name: &str) -> Result<Option<JsonValue>, DbObjectStoreError>;
}
