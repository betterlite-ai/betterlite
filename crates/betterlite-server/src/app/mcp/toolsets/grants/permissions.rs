mod tests;

use betterlite_auth::admitted_user::{ReadFault, UserReads as _};
use betterlite_auth::agent_store::error::AgentStoreError;
use betterlite_auth::auth_cache::keys::USER_NO_MCP_PERMISSION;
use betterlite_auth::auth_cache::{AuthCacheError, WriteOptions, WriteTtl};
use betterlite_auth::auth_key_lookup::permission::KeyPermissionLookup as _;
use betterlite_auth::auth_org_lookup::error::OrgLookupError;
use betterlite_auth::auth_org_lookup::organization::{OrgId, get_org_object};
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::central_auth_checks::fetch::SlotFailure;
use betterlite_auth::central_auth_checks::input::EndUserFetch;
use betterlite_mcp::allowed_union::UnionError;
use betterlite_mcp::auth::object_permission_hydration::reads::{
    CachedLink, EndUserEntitlement, ObjectPermission, ObjectPermissionReads, OrgPermissionLink,
};
use betterlite_mcp::auth::object_permission_hydration::record::AGENT_NO_PERMISSION_SENTINEL;
use betterlite_mcp::server_grants::error::GrantReadError;
use betterlite_mcp::server_grants::{GrantReads as _, ToolGrants};
use betterlite_models::decisions::Json;

use super::Policy;
use super::union::resolve;

#[derive(Debug, thiserror::Error)]
pub(super) enum LookupError {
    #[error(transparent)]
    Cache(#[from] AuthCacheError),
    #[error(transparent)]
    Permission(#[from] PermissionError),
    #[error(transparent)]
    Team(#[from] GrantReadError),
    #[error("MCP user lookup failed: {0:?}")]
    User(ReadFault),
    #[error(transparent)]
    Org(#[from] OrgLookupError),
    #[error(transparent)]
    EndUser(#[from] SlotFailure),
    #[error(transparent)]
    Agent(#[from] AgentStoreError),
    #[error(transparent)]
    AgentLink(#[from] serde_json::Error),
    #[error(transparent)]
    Toolset(#[from] UnionError),
}

type PermissionResult = Result<Option<ObjectPermission>, LookupError>;
type LinkResult = Result<Option<String>, LookupError>;

impl ObjectPermissionReads for &Policy<'_> {
    type Error = LookupError;

    fn has_database(&self) -> bool {
        self.input.ports.team_lookup.database.is_some()
    }

    fn management_ttl(&self) -> f64 {
        self.input.grants.cache.cache.management_object_ttl()
    }

    async fn cached_link(&self, key: &str) -> Result<CachedLink, LookupError> {
        let cached = self.input.grants.cache.cache.async_get(key, false).await;
        let Some(Json::Text(id)) = cached else {
            return Ok(CachedLink::NoUsableLink);
        };
        if id.is_empty() {
            return Ok(CachedLink::NoUsableLink);
        }
        if matches!(
            id.as_str(),
            USER_NO_MCP_PERMISSION | AGENT_NO_PERMISSION_SENTINEL
        ) {
            return Ok(CachedLink::NoPermission);
        }
        Ok(CachedLink::Id(id))
    }

    async fn store_link(&self, key: &str, value: &str, ttl: f64) -> Result<(), LookupError> {
        let options = WriteOptions {
            ttl: Some(WriteTtl { seconds: ttl }),
            local_only: false,
            refresh_ttl: false,
        };
        self.input
            .grants
            .cache
            .cache
            .async_set(Some(key), &value, options)
            .await
            .map_err(LookupError::from)
    }

    async fn permission(
        &self,
        object_permission_id: &str,
        check_db_only: bool,
    ) -> PermissionResult {
        self.input
            .callers
            .users
            .permission(object_permission_id, check_db_only)
            .await
            .map_err(LookupError::from)
    }

    async fn team_permission(&self, team_id: &str, check_db_only: bool) -> PermissionResult {
        let grants = self.server_grants();
        let team = grants.reads.team(team_id, check_db_only).await?;
        Ok(team.and_then(|row| row.object_permission))
    }

    async fn org_object_permission_link(
        &self,
        org_id: &str,
    ) -> Result<OrgPermissionLink, LookupError> {
        let org =
            get_org_object(&self.input.ports.org, OrgId::Text(org_id.to_owned()), false).await;
        match org {
            Ok(row) => Ok(row
                .and_then(|item| item.object_permission_id)
                .map_or(OrgPermissionLink::NoPermission, OrgPermissionLink::Named)),
            Err(OrgLookupError::NotFound { .. }) => Ok(OrgPermissionLink::NoPermission),
            Err(error) => Err(LookupError::Org(error)),
        }
    }

    async fn end_user_entitlement(
        &self,
        end_user_id: &str,
    ) -> Result<Option<EndUserEntitlement>, LookupError> {
        let request = EndUserFetch {
            end_user_id,
            key_end_user_budget_id: None,
            token_end_user_max_budget: None,
        };
        let Some(row) = self.input.ports.fetches.end_user(request).await? else {
            return Ok(None);
        };
        Ok(Some(EndUserEntitlement {
            object_permission: row.object_permission,
            object_permission_id: row.object_permission_id,
        }))
    }

    async fn user_object_permission_link(&self, user_id: &str, check_db_only: bool) -> LinkResult {
        let users = &self.input.callers.users;
        match users.user_by_id(user_id, check_db_only).await {
            Ok(row) => Ok(row.and_then(|record| record.object_permission_id)),
            Err(fault) => Err(LookupError::User(fault)),
        }
    }

    async fn agent_object_permission_link(&self, agent_id: &str) -> LinkResult {
        let agents = &self.input.grants.state.jwt_team_authorization.agents;
        let Some(store) = &agents.store else {
            return Ok(None);
        };
        let agent = store.agents.find_unique(agent_id).await?;
        let permission = agent.and_then(|row| row.object_permission);
        let link = permission
            .as_ref()
            .and_then(|row| row.get("object_permission_id"));
        link.map(|value| serde_json::from_str(value.get()))
            .transpose()
            .map_err(LookupError::from)
    }

    async fn resolve_toolset_grants(
        &self,
        toolset_ids: &[String],
        check_db_only: bool,
    ) -> Result<ToolGrants, LookupError> {
        resolve(self, toolset_ids, check_db_only)
            .await
            .map_err(LookupError::from)
    }
}
