use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access::reads::GrantSources;
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroups;
use betterlite_auth::agent_access_groups::error::AccessGroupsError;
use betterlite_auth::agent_access_groups::reads::AccessGroupReads;
use betterlite_auth::agent_permission_handler::AgentGrantsApi;
use betterlite_auth::agent_permission_handler::error::GrantError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

// LiteLLM's proxy answers an exception that is not an HTTPException with 500
const UNHANDLED_STATUS: u16 = 500;

type Access = Result<AgentAccess, AgentAccessError>;
type Ceiling = Result<Option<BTreeSet<String>>, AgentAccessError>;

// B4780's grant sources over B4779's AgentGrants and B4778's ceilings, both built over the same access group reads
pub struct ServerGrantSources<Grants, Reads> {
    pub grants: Arc<Grants>,
    pub ceilings: Arc<AgentAccessGroups<Reads>>,
}

// derive(Clone) would ask both type parameters to be Clone, while only the Arcs are copied
impl<Grants, Reads> Clone for ServerGrantSources<Grants, Reads> {
    fn clone(&self) -> Self {
        Self {
            grants: Arc::clone(&self.grants),
            ceilings: Arc::clone(&self.ceilings),
        }
    }
}

impl<Grants, Reads> GrantSources for ServerGrantSources<Grants, Reads>
where
    Grants: AgentGrantsApi + Send + Sync,
    Reads: AccessGroupReads + Send,
{
    async fn key_team_access(&self, auth: Option<&UserAPIKeyAuth>, strict: bool) -> Access {
        let access = self
            .grants
            .resolve_key_team_agent_access(auth, strict)
            .await;
        access.map_err(|error| grant_error(&error))
    }

    async fn caller_access(&self, auth: Option<&UserAPIKeyAuth>, strict: bool) -> Access {
        let access = self.grants.agent_caller_access(auth, strict).await;
        access.map_err(|error| grant_error(&error))
    }

    // the managed agent's own object_permission is read as a key grant in strict mode
    async fn key_access_strict(&self, auth: &UserAPIKeyAuth) -> Access {
        let access = self
            .grants
            .get_allowed_agents_for_key(Some(auth), true)
            .await;
        access.map_err(|error| grant_error(&error))
    }

    async fn access_group_ceiling(&self, auth: Option<&UserAPIKeyAuth>, strict: bool) -> Ceiling {
        let ceiling = self.grants.agent_access_group_ceiling(auth, strict).await;
        ceiling.map_err(|error| grant_error(&error))
    }

    // resolve_managed_agent_ceilings reads the record's ids, so the agent id only names it
    async fn managed_ceilings(
        &self,
        _agent_id: &str,
        access_group_ids: &[String],
    ) -> Result<Vec<BTreeSet<String>>, AgentAccessError> {
        let ceilings = self
            .ceilings
            .resolve_managed_agent_ceilings(access_group_ids)
            .await
            .map_err(|error| ceiling_error(&error))?;
        Ok(ceilings
            .into_iter()
            .map(|ceiling| ceiling.agent_ids)
            .collect())
    }
}

// the strict 503 is B4780's policy outage; a read error escapes LiteLLM's handler unhandled
fn grant_error(error: &GrantError) -> AgentAccessError {
    match error {
        GrantError::PolicyUnavailable(_) => AgentAccessError::PolicyUnavailable,
        GrantError::Lookup(_) => AgentAccessError::Rejected {
            status: UNHANDLED_STATUS,
            detail: error.to_string(),
        },
    }
}

// a check_db_only group read raises get_access_object's HTTPException with its status and detail
fn ceiling_error(error: &AccessGroupsError) -> AgentAccessError {
    let AccessGroupsError::Read { source, .. } = error;
    AgentAccessError::Rejected {
        status: source.http().map_or(UNHANDLED_STATUS, |(status, _)| status),
        detail: source.to_string(),
    }
}
