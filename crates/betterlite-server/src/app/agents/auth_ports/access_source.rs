use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_access_groups::ceiling::{AgentAccessGroupCeiling, AgentAccessGroups};
use betterlite_auth::agent_access_groups::error::AccessGroupsError;
use betterlite_auth::agent_caller::caller_auth::agent_caller_auth;
use betterlite_auth::agent_caller::error::AgentCallerError;
use betterlite_auth::agent_caller::loaders::AgentCallerLoaders;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_policy::admission::managed_agent_policy;
use betterlite_auth::auth_model_grants::access_source::AgentAccessSource;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;

use crate::app::agents::services::callers::ServerCallerReads;
use crate::app::agents::services::{AgentServices, SharedAccessGroups};

// B748's six agent collaborators over the shared access group ceilings and caller reads
pub struct RegistryAgentAccess {
    pub ceilings: Arc<AgentAccessGroups<SharedAccessGroups>>,
    pub loaders: AgentCallerLoaders<ServerCallerReads>,
}

impl RegistryAgentAccess {
    #[must_use]
    pub fn new(services: &AgentServices) -> Self {
        Self {
            ceilings: Arc::clone(&services.grants.ceilings),
            loaders: AgentCallerLoaders {
                reads: services.callers.clone(),
            },
        }
    }
}

#[async_trait]
impl AgentAccessSource for RegistryAgentAccess {
    fn managed_policy(&self, auth: Option<&UserAPIKeyAuth>) -> Option<AgentResponse> {
        managed_agent_policy(auth).cloned()
    }

    // managed_agent.access_group_ids or []: the record the key holds, never a registry copy
    async fn managed_ceilings(
        &self,
        policy: &AgentResponse,
    ) -> Result<Vec<AgentAccessGroupCeiling>, AccessGroupsError> {
        let access_group_ids = policy.access_group_ids.as_deref().unwrap_or_default();
        self.ceilings
            .resolve_managed_agent_ceilings(access_group_ids)
            .await
    }

    async fn unmanaged_ceiling(
        &self,
        agent_id: &str,
    ) -> Result<Option<AgentAccessGroupCeiling>, AccessGroupsError> {
        self.ceilings.resolve_agent_ceiling(agent_id, false).await
    }

    async fn caller_auth(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Option<UserAPIKeyAuth>, AgentCallerError> {
        agent_caller_auth(auth)
    }

    async fn caller_team(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, AgentCallerError> {
        self.loaders.load_agent_caller_team(auth).await
    }

    async fn caller_user(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Option<LiteLLMUserTable>, AgentCallerError> {
        self.loaders.load_agent_caller_user(auth).await
    }
}
