use std::future::Future;

use betterlite_core::agents::{AgentConfig, AgentResponse, PatchAgentRequest};

use super::AgentWriteStore;
use crate::agent_persistence::AgentChangePublisher;
use crate::agent_persistence::AgentStore;
use crate::agent_persistence::error::AgentPersistenceError;

// B4777's store, forwarded unchanged; the routes own the order and the mapping, not the SQL.
pub struct PgAgentWriteStore<P: AgentChangePublisher> {
    pub store: AgentStore<P>,
}

impl<P: AgentChangePublisher> AgentWriteStore for PgAgentWriteStore<P> {
    fn add_agent(
        &self,
        agent: &AgentConfig,
        created_by: &str,
        agent_id: Option<&str>,
    ) -> impl Future<Output = Result<AgentResponse, AgentPersistenceError>> + Send {
        self.store.add_agent_to_db(agent, created_by, agent_id)
    }

    fn update_agent(
        &self,
        agent_id: &str,
        agent: &AgentConfig,
        updated_by: &str,
    ) -> impl Future<Output = Result<AgentResponse, AgentPersistenceError>> + Send {
        self.store.update_agent_in_db(agent_id, agent, updated_by)
    }

    fn patch_agent(
        &self,
        agent_id: &str,
        agent: &PatchAgentRequest,
        updated_by: &str,
    ) -> impl Future<Output = Result<AgentResponse, AgentPersistenceError>> + Send {
        self.store.patch_agent_in_db(agent_id, agent, updated_by)
    }

    fn delete_agent(
        &self,
        agent_id: &str,
    ) -> impl Future<Output = Result<(), AgentPersistenceError>> + Send {
        self.store.delete_agent_from_db(agent_id)
    }
}
