mod tests;

use async_trait::async_trait;
use betterlite_auth::admitted_user::{ReadFault, UserReads};
use betterlite_auth::agent_store::error::AgentStoreError;
use betterlite_auth::auth_cache::keys::USER_NO_MCP_PERMISSION;
use betterlite_auth::auth_cache::{AuthCacheError, WriteOptions, WriteTtl};
use betterlite_auth::auth_org_lookup::error::OrgLookupError;
use betterlite_auth::auth_org_lookup::organization::{OrgId, get_org_object};
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionSource, PermissionError, PermissionStores, get_object_permission,
};
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::UserLookupRequest;
use betterlite_auth::central_auth_checks::fetch::SlotFailure;
use betterlite_auth::central_auth_checks::input::EndUserFetch;
use betterlite_auth::ui_session_identity::UiSessionTeams;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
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
use crate::app::agents::services::targets::identity_store;

#[derive(Debug, thiserror::Error)]
pub(super) enum LookupError {
    #[error(transparent)]
    Cache(#[from] AuthCacheError),
    #[error(transparent)]
    Permission(#[from] PermissionError),
    #[error(transparent)]
    Team(#[from] GrantReadError),
    #[error(transparent)]
    User(#[from] UserLookupError),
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

#[async_trait]
impl UiSessionTeams for &Policy<'_> {
    fn has_database(&self) -> bool {
        self.input.users.has_database()
    }

    async fn user_teams(
        &self,
        user_id: &str,
        fresh: bool,
    ) -> Result<Option<Vec<String>>, UserLookupError> {
        self.input.users.user_teams(user_id, fresh).await
    }
}

async fn user(
    policy: &Policy<'_>,
    id: &str,
    fresh: bool,
) -> Result<Option<LiteLLMUserTable>, UserLookupError> {
    let request = UserLookupRequest {
        user_id: Some(id),
        sso_user_id: None,
        user_email: None,
        user_id_upsert: false,
        check_db_only: Some(fresh),
    };
    Box::pin(policy.input.users.get_user_object(request)).await
}

type PermissionResult<E = LookupError> = Result<Option<ObjectPermission>, E>;
type ReloadPermission = PermissionResult<ReadFault>;
type LinkResult = Result<Option<String>, LookupError>;

impl UserReads for &Policy<'_> {
    fn has_database(&self) -> bool {
        self.input.users.has_database()
    }

    async fn user_by_id(
        &self,
        user_id: &str,
        fresh: bool,
    ) -> Result<Option<LiteLLMUserTable>, ReadFault> {
        user(self, user_id, fresh)
            .await
            .map_err(|error| match error {
                UserLookupError::Unavailable(source) => ReadFault::DatabaseUnavailable {
                    message: source.to_string(),
                },
                UserLookupError::NotFound(_)
                | UserLookupError::NoDatabase
                | UserLookupError::UserMissing(_)
                | UserLookupError::PreLookup(_) => ReadFault::Refused,
            })
    }

    async fn object_permission(&self, object_permission_id: &str, fresh: bool) -> ReloadPermission {
        self.permission(object_permission_id, fresh)
            .await
            .map_err(|error| ReadFault::Other(error.to_string()))
    }
}

impl ObjectPermissionReads for &Policy<'_> {
    type Error = LookupError;

    fn has_database(&self) -> bool {
        self.input.ports.team_lookup.database.is_some()
    }

    fn management_ttl(&self) -> f64 {
        self.input
            .grants
            .state
            .shared
            .auth_cache
            .management_object_ttl()
    }

    async fn cached_link(&self, key: &str) -> Result<CachedLink, LookupError> {
        let cache = &self.input.grants.state.shared.auth_cache;
        let Some(Json::Text(value)) = cache.async_get(key, false).await else {
            return Ok(CachedLink::NoUsableLink);
        };
        Ok(match value.as_str() {
            USER_NO_MCP_PERMISSION | AGENT_NO_PERMISSION_SENTINEL => CachedLink::NoPermission,
            "" => CachedLink::NoUsableLink,
            _ => CachedLink::Id(value),
        })
    }

    async fn store_link(&self, key: &str, value: &str, ttl: f64) -> Result<(), LookupError> {
        let cache = &self.input.grants.state.shared.auth_cache;
        let options = WriteOptions {
            ttl: Some(WriteTtl { seconds: ttl }),
            local_only: false,
            refresh_ttl: false,
        };
        cache.async_set(Some(key), &value, options).await?;
        Ok(())
    }

    async fn permission(
        &self,
        object_permission_id: &str,
        check_db_only: bool,
    ) -> PermissionResult {
        let teams = &self.input.ports.team_lookup;
        let source = ObjectPermissionSource {
            cache: teams.permission_cache.as_ref(),
            stores: teams.database.as_ref().map(|db| PermissionStores {
                normal: db.permission_reader.as_ref(),
                writer: db.permission_writer.as_ref(),
            }),
        };
        get_object_permission(&source, object_permission_id, check_db_only)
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
        let row = self.input.ports.fetches.end_user(request).await?;
        Ok(row.map(|end| EndUserEntitlement {
            object_permission: end.object_permission,
            object_permission_id: end.object_permission_id,
        }))
    }

    async fn user_object_permission_link(&self, user_id: &str, check_db_only: bool) -> LinkResult {
        let row = user(self, user_id, check_db_only).await?;
        Ok(row.and_then(|item| item.object_permission_id))
    }

    async fn agent_object_permission_link(&self, agent_id: &str) -> LinkResult {
        let Some(store) = identity_store(&self.input.grants.state.shared) else {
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
