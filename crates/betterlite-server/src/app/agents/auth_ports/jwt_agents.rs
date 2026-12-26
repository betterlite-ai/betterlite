use std::sync::Arc;

use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::jwt_claims::handler::AgentLookup as HandlerAgentLookup;
use betterlite_auth::jwt_keys::agent::AgentLookup;

// B761's lookup over the shared registry itself, so an agent registered after startup still matches its claim
pub struct RegistryJwtAgents {
    pub registry: Arc<AgentRegistry>,
}

impl AgentLookup for RegistryJwtAgents {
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

impl HandlerAgentLookup for RegistryJwtAgents {}
