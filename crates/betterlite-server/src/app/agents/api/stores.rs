use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::agent_store::AgentIdentityStore;
use betterlite_auth::agent_store::agent::load;
use betterlite_auth::identity::{AgentIdentityFailure, FailureCode};
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{
    AgentRowLookup, KnownAgent, PortFailure,
};
use betterlite_server_mcp::agent_endpoints::agent_reads::AgentReads as _;
use betterlite_server_mcp::agent_endpoints::agent_reads::postgres::PgAgentReads;
use betterlite_server_mcp::agent_endpoints::identity_admin::routes::IdentityStatusReads;

// B4781's status reads over B4773's store; LiteLLM builds the store without a database too, and its read then fails
#[derive(Clone)]
pub struct StoreIdentityStatus {
    pub store: Option<AgentIdentityStore>,
}

impl IdentityStatusReads for StoreIdentityStatus {
    async fn agent(&self, agent_id: &str) -> Result<Option<PolicyAgent>, AgentIdentityFailure> {
        let store = self.store.as_ref().ok_or_else(|| AgentIdentityFailure {
            code: FailureCode::PolicyUnavailable,
            message: String::from("Agent policy could not be loaded"),
        })?;
        load(store, agent_id).await
    }
}

// agents_table(prisma_client).find_unique through B4784's read, the kill switch kept typed so Debug never prints its secrets
pub struct DatabaseAgentRows {
    pub reads: Arc<PgAgentReads>,
}

#[async_trait]
impl AgentRowLookup for DatabaseAgentRows {
    async fn agent_row(&self, agent_id: &str) -> Result<Option<KnownAgent>, PortFailure> {
        let found = self
            .reads
            .agent_row(agent_id)
            .await
            .map_err(|error| PortFailure {
                source: Box::new(error),
            })?;
        Ok(found.map(|agent| KnownAgent {
            agent_id: agent.agent_id,
            agent_name: agent.agent_name,
            kill_switch: agent.kill_switch,
        }))
    }
}
