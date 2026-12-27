use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use serde::Serialize;

use super::error::AgentActivityError;
use super::ports::{AgentGrants, AgentRows, AgentsFeatureGate};

#[cfg(test)]
pub(crate) mod tests;

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct AgentMetadata {
    pub agent_name: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct AgentActivityScope {
    pub agent_ids: Option<Vec<String>>,
    pub agent_metadata: BTreeMap<String, AgentMetadata>,
}

pub struct AgentActivityResolver<Grants, Rows, Features> {
    pub grants: Grants,
    pub rows: Rows,
    pub features: Features,
}

impl<Grants: AgentGrants, Rows: AgentRows, Features: AgentsFeatureGate>
    AgentActivityResolver<Grants, Rows, Features>
{
    pub async fn resolve_scope(
        &self,
        agent_ids: Option<Vec<String>>,
        auth: &UserAPIKeyAuth,
    ) -> Result<AgentActivityScope, AgentActivityError> {
        self.features.check_agents(auth).await?;
        let resolved = if user_api_key_has_admin_view(auth) {
            agent_ids
        } else {
            let permitted = self.permitted(auth).await?;
            Some(match agent_ids {
                Some(mut ids) if !ids.is_empty() => {
                    ids.retain(|id| permitted.contains(id));
                    ids
                }
                Some(_) | None => permitted.into_iter().collect(),
            })
        };
        let rows = match resolved.as_deref() {
            None => self.rows.all_agents().await?,
            Some([]) => Vec::new(),
            Some(ids) => self.rows.agents_with_ids(ids).await?,
        };
        let agent_metadata = rows
            .into_iter()
            .map(|row| {
                (
                    row.agent_id,
                    AgentMetadata {
                        agent_name: row.agent_name,
                    },
                )
            })
            .collect();
        Ok(AgentActivityScope {
            agent_ids: resolved,
            agent_metadata,
        })
    }

    async fn permitted(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<BTreeSet<String>, AgentActivityError> {
        if let AgentAccess::Restricted(ids) = self.grants.agent_access(auth).await? {
            return Ok(ids);
        }
        // Unrestricted invocation still limits daily spend to agents created by this caller.
        let Some(user_id) = key_identity(auth).user_id else {
            return Ok(BTreeSet::new());
        };
        let owned = self.rows.agents_created_by(user_id).await?;
        Ok(owned.into_iter().map(|row| row.agent_id).collect())
    }
}
