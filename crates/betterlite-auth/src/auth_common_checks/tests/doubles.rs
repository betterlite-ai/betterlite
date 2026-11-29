use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;

use crate::agent_access_groups::ceiling::AgentAccessGroupCeiling;
use crate::agent_access_groups::error::AccessGroupsError;
use crate::agent_caller::error::AgentCallerError;
use crate::agent_policy::AgentResponse;
use crate::auth_cache::AuthCacheError;
use crate::auth_model_grants::access_source::AgentAccessSource;
use crate::auth_org_lookup::organization::OrgLookup;
use crate::auth_org_lookup::ports::{OrgCache, OrgStore, StoreAnswer};
use crate::auth_prefetch::rows::CachedProject;
use crate::resolved_key::auth::UserAPIKeyAuth;

// a registered agent whose access group holds no models, so every model it calls is denied
pub(crate) struct EmptyCeiling;

#[async_trait]
impl AgentAccessSource for EmptyCeiling {
    fn managed_policy(&self, _auth: Option<&UserAPIKeyAuth>) -> Option<AgentResponse> {
        None
    }

    async fn managed_ceilings(
        &self,
        _policy: &AgentResponse,
    ) -> Result<Vec<AgentAccessGroupCeiling>, AccessGroupsError> {
        Ok(Vec::new())
    }

    async fn unmanaged_ceiling(
        &self,
        _agent_id: &str,
    ) -> Result<Option<AgentAccessGroupCeiling>, AccessGroupsError> {
        Ok(Some(AgentAccessGroupCeiling {
            access_group_ids: Vec::new(),
            models: BTreeSet::new(),
            mcp_server_ids: BTreeSet::new(),
            agent_ids: BTreeSet::new(),
        }))
    }

    async fn caller_auth(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<UserAPIKeyAuth>, AgentCallerError> {
        Ok(None)
    }

    async fn caller_team(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, AgentCallerError> {
        Ok(None)
    }

    async fn caller_user(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<LiteLLMUserTable>, AgentCallerError> {
        Ok(None)
    }
}

// the B879 store and cache over one seeded organization row, so the organization budget check can price it
struct ScriptedOrg {
    row: String,
    // one write-through slot: the lookup reads it empty, misses, and caches the row it decoded
    cached: Mutex<Option<OrganizationTable>>,
}

#[async_trait]
impl OrgCache for ScriptedOrg {
    async fn read_org(
        &self,
        _key: &str,
        _local_only: bool,
    ) -> Result<Option<OrganizationTable>, AuthCacheError> {
        Ok(self
            .cached
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }

    async fn write_org(
        &self,
        _key: &str,
        org: &OrganizationTable,
        _ttl: f64,
    ) -> Result<(), AuthCacheError> {
        *self.cached.lock().unwrap_or_else(PoisonError::into_inner) = Some(org.clone());
        Ok(())
    }

    async fn read_project(&self, _key: &str) -> Result<Option<CachedProject>, AuthCacheError> {
        Ok(None)
    }

    async fn write_project(
        &self,
        _key: &str,
        _project: &CachedProject,
        _ttl: f64,
    ) -> Result<(), AuthCacheError> {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        60.0_f64
    }
}

#[async_trait]
impl OrgStore for ScriptedOrg {
    async fn find_org(&self, _org_id: &str, _include_budget: bool) -> StoreAnswer<Option<String>> {
        Ok(Some(self.row.clone()))
    }

    async fn find_by_alias(&self, _org_alias: &str) -> StoreAnswer<Vec<String>> {
        Ok(Vec::new())
    }

    async fn find_project(&self, _project_id: &str) -> StoreAnswer<Option<String>> {
        Ok(None)
    }
}

pub(crate) fn org_lookup(row: &str) -> OrgLookup {
    let shared = Arc::new(ScriptedOrg {
        row: row.to_owned(),
        cached: Mutex::new(None),
    });
    let cache: Arc<dyn OrgCache> = Arc::<ScriptedOrg>::clone(&shared);
    let store: Arc<dyn OrgStore> = Arc::clone(&shared);
    OrgLookup {
        store: Some(store),
        cache,
        in_memory_ttl: 60.0_f64,
    }
}
