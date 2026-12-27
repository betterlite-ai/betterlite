use super::{AuthToolsetCache, View, read, registry::union};
use betterlite_auth::admitted_user::{ReadFault, UserReads as _};
use betterlite_auth::auth_cache::{WriteOptions, WriteTtl, keys::USER_NO_MCP_PERMISSION};
use betterlite_auth::auth_key_lookup::permission::KeyPermissionLookup as _;
use betterlite_auth::auth_org_lookup::error::OrgLookupError;
use betterlite_auth::auth_org_lookup::organization::{OrgId, get_org_object};
use betterlite_auth::auth_team_lookup::lookup::{TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::central_auth_checks::input::EndUserFetch;
use betterlite_mcp::allowed_union::{
    CacheValue, ToolsetCache, UnionError, toolsets::ToolsetPermissions as _,
};
use betterlite_mcp::auth::object_permission_hydration::{
    reads::{
        CachedLink, EndUserEntitlement, ObjectPermission, ObjectPermissionReads, OrgPermissionLink,
    },
    record::AGENT_NO_PERMISSION_SENTINEL,
};
use betterlite_mcp::server_grants::ToolGrants;
use betterlite_models::decisions::Json;
use std::time::Duration;
impl ToolsetCache for AuthToolsetCache {
    async fn get(&self, key: &str) -> Result<Option<CacheValue>, UnionError> {
        // The model decoder accepts only objects, but submitted server IDs are stored as lists.
        let Some(cached) = self.cache.async_get(key, false).await else {
            return Ok(None);
        };
        let value = read(serde_json::to_value(cached))?;
        Ok(serde_json::from_value(value).ok())
    }
    async fn set(&self, key: &str, value: CacheValue, ttl_secs: u64) -> Result<(), UnionError> {
        let seconds = Duration::from_secs(ttl_secs).as_secs_f64();
        let options = WriteOptions {
            ttl: Some(WriteTtl { seconds }),
            local_only: false,
            refresh_ttl: false,
        };
        read(self.cache.async_set(Some(key), &value, options).await)
    }
    async fn delete(&self, key: &str) -> Result<(), UnionError> {
        read(self.cache.async_delete_keys(&[key.to_owned()]).await)
    }
}
impl ObjectPermissionReads for &View<'_> {
    type Error = UnionError;
    fn has_database(&self) -> bool {
        self.data.sources.access.stores.is_some()
    }
    fn management_ttl(&self) -> f64 {
        self.data.sources.access.cache.cache.management_object_ttl()
    }
    async fn cached_link(&self, key: &str) -> Result<CachedLink, Self::Error> {
        let cache = &self.data.sources.access.cache.cache;
        let Some(Json::Text(value)) = cache.async_get(key, false).await else {
            return Ok(CachedLink::NoUsableLink);
        };
        Ok(match value.as_str() {
            USER_NO_MCP_PERMISSION | AGENT_NO_PERMISSION_SENTINEL => CachedLink::NoPermission,
            "" => CachedLink::NoUsableLink,
            _ => CachedLink::Id(value),
        })
    }
    async fn store_link(&self, key: &str, value: &str, ttl: f64) -> Result<(), Self::Error> {
        let cache = &self.data.sources.access.cache.cache;
        let options = WriteOptions {
            ttl: Some(WriteTtl { seconds: ttl }),
            local_only: false,
            refresh_ttl: false,
        };
        read(cache.async_set(Some(key), &value, options).await)
    }
    async fn permission(&self, object_permission_id: &str, check_db_only: bool) -> GrantResult {
        let users = &self.data.sources.users;
        read(users.permission(object_permission_id, check_db_only).await)
    }
    async fn team_permission(&self, team_id: &str, check_db_only: bool) -> GrantResult {
        let source = if check_db_only {
            TeamSource::Writer
        } else {
            TeamSource::CacheThenDatabase
        };
        let request = TeamRequest {
            team_id,
            source,
            team_id_upsert: false,
        };
        let row = read(get_team_object(&self.data.sources.users.teams, request).await)?;
        Ok(row.team.fields.object_permission)
    }
    async fn org_object_permission_link(
        &self,
        org_id: &str,
    ) -> Result<OrgPermissionLink, Self::Error> {
        let org = &self.data.ports.org;
        match get_org_object(org, OrgId::Text(org_id.to_owned()), false).await {
            Ok(Some(row)) => Ok(row
                .object_permission_id
                .map_or(OrgPermissionLink::NoPermission, OrgPermissionLink::Named)),
            Ok(None) | Err(OrgLookupError::NotFound { .. }) => Ok(OrgPermissionLink::NoPermission),
            Err(error) => Err(UnionError::Failed(error.to_string())),
        }
    }
    async fn end_user_entitlement(
        &self,
        end_user_id: &str,
    ) -> Result<Option<EndUserEntitlement>, Self::Error> {
        let request = EndUserFetch {
            end_user_id,
            key_end_user_budget_id: None,
            token_end_user_max_budget: None,
        };
        let row = read(self.data.ports.fetches.end_user(request).await)?;
        Ok(row.map(|user| EndUserEntitlement {
            object_permission: user.object_permission,
            object_permission_id: user.object_permission_id,
        }))
    }
    async fn user_object_permission_link(&self, user_id: &str, check_db_only: bool) -> LinkResult {
        let lookup = self.data.sources.users.user_by_id(user_id, check_db_only);
        let user = lookup.await.map_err(link_error)?;
        Ok(user.and_then(|row| row.object_permission_id))
    }
    async fn agent_object_permission_link(&self, agent_id: &str) -> LinkResult {
        let Some(stores) = &self.data.sources.access.stores else {
            return Ok(None);
        };
        let client = read(stores.read_target().session().await)?;
        let sql = r#"SELECT object_permission_id FROM "LiteLLM_AgentsTable" WHERE agent_id = $1"#;
        let Some(row) = read(client.query_opt(sql, &[&agent_id]).await)? else {
            return Ok(None);
        };
        read(row.try_get("object_permission_id"))
    }
    async fn resolve_toolset_grants(
        &self,
        toolset_ids: &[String],
        check_db_only: bool,
    ) -> Result<ToolGrants, Self::Error> {
        union(self)
            .resolve_toolset_permissions(toolset_ids, check_db_only)
            .await
    }
}

type GrantResult = Result<Option<ObjectPermission>, UnionError>;
type LinkResult = Result<Option<String>, UnionError>;

pub(super) fn link_error(fault: ReadFault) -> UnionError {
    UnionError::Failed(match fault {
        ReadFault::DatabaseUnavailable { message } | ReadFault::Other(message) => message,
        ReadFault::Refused => "MCP user lookup refused".to_owned(),
    })
}
