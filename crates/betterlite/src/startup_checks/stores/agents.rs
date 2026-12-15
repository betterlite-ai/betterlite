use std::sync::Arc;

use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::jwt_claims::handler::AgentLookup as HandlerAgentLookup;
use betterlite_auth::jwt_keys::agent::AgentLookup;

pub struct RegistryAgents {
    pub registry: Arc<AgentRegistry>,
}

impl AgentLookup for RegistryAgents {
    fn get_agent_list(&self) -> Vec<AgentResponse> {
        self.registry.get_agent_list(None)
    }

    fn get_agent_by_id(&self, agent_id: &str) -> Option<AgentResponse> {
        self.registry.get_agent_by_id(agent_id)
    }

    fn get_agent_by_name(&self, agent_name: &str) -> Option<AgentResponse> {
        self.registry.get_agent_by_name(agent_name)
    }
}

impl HandlerAgentLookup for RegistryAgents {}
