use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_access::humans::{DelegatedTeamRequest, resolve_delegated_agent_team};
use betterlite_auth::agent_access::reads::{GrantSources, HumanSources, TargetAgents};
use betterlite_auth::agent_access::resolver::AgentAccessResolver;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::jwt_team_authorization::error::AuthorizationError;
use betterlite_auth::jwt_team_authorization::managed::{Delegation, ManagedAgentTeam};

pub struct ResolverAgentTeam<Grants, Targets, Humans> {
    pub resolver: Arc<AgentAccessResolver<Grants, Targets, Humans>>,
}

#[async_trait]
impl<Grants, Targets, Humans> ManagedAgentTeam for ResolverAgentTeam<Grants, Targets, Humans>
where
    Grants: GrantSources + Send,
    Targets: TargetAgents + Send,
    Humans: HumanSources + Send,
{
    async fn resolve(&self, request: Delegation) -> Result<Option<String>, AuthorizationError> {
        let delegation = DelegatedTeamRequest {
            user_id: request.user_id.as_deref(),
            agent_id: &request.agent_id,
            team_id: request.selected_team.as_deref(),
            explicit_team: request.explicit_team,
            allowed_team_ids: request.allowed_team_ids.as_ref(),
        };
        resolve_delegated_agent_team(&self.resolver, &delegation)
            .await
            .map_err(|error| {
                let failure = AuthFailure::Http {
                    detail: error.to_string(),
                    status_code: error.status(),
                    param: None,
                    invalid_virtual_key: false,
                };
                AuthorizationError::Managed(Box::new(
                    as_proxy_exception(&failure).exception().clone(),
                ))
            })
    }
}
