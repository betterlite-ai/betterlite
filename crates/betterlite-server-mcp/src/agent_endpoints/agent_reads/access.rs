use std::collections::BTreeSet;

use async_trait::async_trait;
use betterlite_auth::agent_access::allowed::is_agent_allowed;
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access::listing::accessible_agents;
use betterlite_auth::agent_access::reads::{GrantSources, HumanSources, TargetAgents};
use betterlite_auth::agent_access::resolver::{AgentAccessResolver, resolve_agent_access};
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

// B4780's resolver behind one object, so the routes keep no generic parameters of their own.
#[async_trait]
pub trait AgentAccessPolicy: Send + Sync {
    async fn accessible(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Vec<AgentResponse>, AgentAccessError>;

    async fn allowed(
        &self,
        agent_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<bool, AgentAccessError>;

    // resolve_agent_access with strict false, the mode both model list helpers use.
    async fn resolved(&self, auth: &UserAPIKeyAuth) -> Result<AgentAccess, AgentAccessError>;
}

#[async_trait]
impl<Grants, Targets, Humans> AgentAccessPolicy for AgentAccessResolver<Grants, Targets, Humans>
where
    Grants: GrantSources + Send,
    Targets: TargetAgents + Send,
    Humans: HumanSources + Send,
{
    async fn accessible(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Vec<AgentResponse>, AgentAccessError> {
        accessible_agents(self, auth, None).await
    }

    async fn allowed(
        &self,
        agent_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<bool, AgentAccessError> {
        is_agent_allowed(self, agent_id, Some(auth)).await
    }

    async fn resolved(&self, auth: &UserAPIKeyAuth) -> Result<AgentAccess, AgentAccessError> {
        resolve_agent_access(self, Some(auth), false).await
    }
}

// The registry id lookups the reads need, erased so tests can answer them without config loading.
pub trait AgentRegistryAccess: Send + Sync {
    fn ids_for_agent(&self, agent_id: &str) -> BTreeSet<String>;
    fn get_agent_by_id(&self, agent_id: &str) -> Option<AgentResponse>;
}

impl AgentRegistryAccess for AgentRegistry {
    fn ids_for_agent(&self, agent_id: &str) -> BTreeSet<String> {
        AgentRegistryApi::ids_for_agent(self, agent_id)
    }

    fn get_agent_by_id(&self, agent_id: &str) -> Option<AgentResponse> {
        AgentRegistryApi::get_agent_by_id(self, agent_id)
    }
}
