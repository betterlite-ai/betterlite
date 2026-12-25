pub(crate) mod tests;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{Arc, Weak};

use betterlite_auth::auth_cache::keys::USER_NO_MCP_PERMISSION;
use betterlite_auth::auth_cache::{AuthCacheError, WriteOptions, WriteTtl};
use betterlite_auth::auth_org_lookup::error::OrgLookupError;
use betterlite_auth::auth_org_lookup::organization::{OrgId, get_org_object};
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::{TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::UserLookupRequest;
use betterlite_auth::central_auth_checks::fetch::SlotFailure;
use betterlite_auth::central_auth_checks::input::EndUserFetch;
use betterlite_config::sections::mcp_toolset_storage::sql::MCPToolsetRepository;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::allowed_union::UnionError;
use betterlite_mcp::allowed_union::toolsets::{ToolsetPermissions as _, ToolsetResolver};
use betterlite_mcp::auth::object_permission_hydration::reads::{
    CachedLink, EndUserEntitlement, ObjectPermission, ObjectPermissionReads, OrgPermissionLink,
};
use betterlite_mcp::auth::object_permission_hydration::record::AGENT_NO_PERMISSION_SENTINEL;
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::union_reads::LiveUnionReads;

use crate::app::mcp::identity::subjects::installed_keys;
use crate::app::mcp::toolsets::cache::AuthToolsetCache;
use crate::app::mcp::toolsets::store::ToolsetStore;
use crate::state::ServerState;
use crate::state::central_auth_checks::CentralPorts;
use crate::state::shared::routed_stores;

// AgentsRepository(prisma_client).table.find_unique(where={"agent_id": agent_id}), of which only the link is read
const AGENT_PERMISSION_LINK: &str =
    r#"SELECT "object_permission_id" FROM "LiteLLM_AgentsTable" WHERE "agent_id" = $1"#;

#[derive(Debug, thiserror::Error)]
pub enum PermissionReadError {
    #[error("the proxy's auth lookups could not be installed")]
    NotInstalled,
    #[error(transparent)]
    Cache(#[from] AuthCacheError),
    #[error(transparent)]
    Permission(#[from] PermissionError),
    #[error(transparent)]
    Team(#[from] TeamLookupError),
    #[error(transparent)]
    Org(#[from] OrgLookupError),
    #[error(transparent)]
    EndUser(#[from] SlotFailure),
    #[error(transparent)]
    User(#[from] UserLookupError),
    #[error(transparent)]
    Agent(#[from] DbError),
    #[error(transparent)]
    Toolsets(#[from] UnionError),
}

// B4668's reads over the proxy's own lookups and user_api_key_cache, so every MCP level shares their caches
#[derive(Clone)]
pub struct ServerObjectPermissions {
    // weak, since the MCP state lives inside the server state it reads
    pub state: Weak<ServerState>,
    pub database: Option<Arc<PostgresStore>>,
    pub cache: AuthToolsetCache,
    pub toolsets: Arc<ToolsetStore>,
    pub toolset_ttl_secs: u64,
}

impl ServerObjectPermissions {
    // the team, org and end-user lookups common_checks composes once
    pub(super) fn central(&self) -> Result<Arc<CentralPorts>, PermissionReadError> {
        let state = self
            .state
            .upgrade()
            .ok_or(PermissionReadError::NotInstalled)?;
        state
            .virtual_key_auth
            .central_ports
            .install(
                &state,
                || routed_stores(&state),
                &state.auth_key_lookup.tasks,
            )
            .ok_or(PermissionReadError::NotInstalled)
    }
}

impl ObjectPermissionReads for ServerObjectPermissions {
    type Error = PermissionReadError;

    fn has_database(&self) -> bool {
        self.database.is_some()
    }

    fn management_ttl(&self) -> f64 {
        self.cache.cache.management_object_ttl()
    }

    // a sentinel is a known absence, a non-empty id a link, and anything else a miss the row read settles
    async fn cached_link(&self, key: &str) -> Result<CachedLink, PermissionReadError> {
        let link = match self.cache.cache.async_get(key, false).await {
            Some(Json::Text(text))
                if text == USER_NO_MCP_PERMISSION || text == AGENT_NO_PERMISSION_SENTINEL =>
            {
                CachedLink::NoPermission
            }
            Some(Json::Text(text)) if !text.is_empty() => CachedLink::Id(text),
            Some(
                Json::Text(_)
                | Json::Null
                | Json::Bool(_)
                | Json::Number(_)
                | Json::List(_)
                | Json::Object(_),
            )
            | None => CachedLink::NoUsableLink,
        };
        Ok(link)
    }

    async fn store_link(
        &self,
        key: &str,
        value: &str,
        ttl: f64,
    ) -> Result<(), PermissionReadError> {
        let options = WriteOptions {
            ttl: Some(WriteTtl { seconds: ttl }),
            local_only: false,
            refresh_ttl: false,
        };
        self.cache
            .cache
            .async_set(Some(key), &value, options)
            .await?;
        Ok(())
    }

    // get_object_permission through the permission source the key lookup composes, so both share one cache
    async fn permission(
        &self,
        object_permission_id: &str,
        check_db_only: bool,
    ) -> Result<Option<ObjectPermission>, PermissionReadError> {
        let (_server, composed) = installed_keys(&self.state)
            .await
            .ok_or(PermissionReadError::NotInstalled)?;
        let permissions = composed
            .lookups
            .permissions
            .clone()
            .ok_or(PermissionError::NoDatabase)?;
        Ok(permissions
            .permission(object_permission_id, check_db_only)
            .await?)
    }

    // _get_team_object_permission: get_team_object already loads the team's object_permission
    async fn team_permission(
        &self,
        team_id: &str,
        check_db_only: bool,
    ) -> Result<Option<ObjectPermission>, PermissionReadError> {
        let central = self.central()?;
        let request = TeamRequest {
            team_id,
            source: if check_db_only {
                TeamSource::Writer
            } else {
                TeamSource::CacheThenDatabase
            },
            team_id_upsert: false,
        };
        let team = get_team_object(&central.team_lookup, request).await?;
        Ok(team.team.object_permission)
    }

    // OrganizationNotFoundError is a confirmed absence; every other failure is an unresolved ceiling
    async fn org_object_permission_link(
        &self,
        org_id: &str,
    ) -> Result<OrgPermissionLink, PermissionReadError> {
        let central = self.central()?;
        let found = match get_org_object(&central.org, OrgId::Text(org_id.to_owned()), false).await
        {
            Ok(found) => found,
            Err(OrgLookupError::NotFound { .. }) => return Ok(OrgPermissionLink::NoPermission),
            Err(error) => return Err(PermissionReadError::Org(error)),
        };
        let linked = found
            .and_then(|org| org.object_permission_id)
            .filter(|id| !id.is_empty());
        Ok(linked.map_or(OrgPermissionLink::NoPermission, OrgPermissionLink::Named))
    }

    // get_end_user_object(route="/mcp") with no key budget, as the MCP level calls it
    async fn end_user_entitlement(
        &self,
        end_user_id: &str,
    ) -> Result<Option<EndUserEntitlement>, PermissionReadError> {
        let central = self.central()?;
        let request = EndUserFetch {
            end_user_id,
            token_end_user_max_budget: None,
            key_end_user_budget_id: None,
        };
        let found = central.fetches.end_user(request).await?;
        Ok(found.map(|row| EndUserEntitlement {
            object_permission: row.object_permission,
            object_permission_id: row.object_permission_id,
        }))
    }

    async fn user_object_permission_link(
        &self,
        user_id: &str,
        check_db_only: bool,
    ) -> Result<Option<String>, PermissionReadError> {
        let state = self
            .state
            .upgrade()
            .ok_or(PermissionReadError::NotInstalled)?;
        let tasks = &state.auth_key_lookup.tasks;
        let users = state
            .auth_key_validation
            .user_lookup(&state, Some(tasks))
            .ok_or(PermissionReadError::NotInstalled)?;
        let request = UserLookupRequest {
            user_id: Some(user_id),
            sso_user_id: None,
            user_email: None,
            user_id_upsert: false,
            check_db_only: Some(check_db_only),
        };
        let found = users.get_user_object(request).await?;
        Ok(found
            .and_then(|user| user.object_permission_id)
            .filter(|id| !id.is_empty()))
    }

    // the caller answers None without a prisma client before it reads the agent row
    async fn agent_object_permission_link(
        &self,
        agent_id: &str,
    ) -> Result<Option<String>, PermissionReadError> {
        let Some(store) = self.database.as_deref() else {
            return Ok(None);
        };
        let session = store.session().await?;
        let row = session
            .query_opt(AGENT_PERMISSION_LINK, &[&agent_id])
            .await
            .map_err(backend::<Infallible>)?;
        let linked = row
            .map(|found| found.try_get::<_, Option<String>>(0))
            .transpose()
            .map_err(backend::<Infallible>)?;
        Ok(linked.flatten().filter(|id| !id.is_empty()))
    }

    // resolve_toolset_tool_permissions answers {} without a prisma client, fresh or not
    async fn resolve_toolset_grants(
        &self,
        toolset_ids: &[String],
        check_db_only: bool,
    ) -> Result<BTreeMap<String, Vec<String>>, PermissionReadError> {
        let repository = self.toolsets.repository();
        let reads: LiveUnionReads<'_, McpTableStore<'_>, MCPToolsetRepository<'_>> =
            LiveUnionReads {
                submitted: None,
                toolsets: self.database.as_ref().map(|_store| &repository),
            };
        let resolver = ToolsetResolver {
            reads: &reads,
            cache: &self.cache,
            ttl_secs: self.toolset_ttl_secs,
        };
        Ok(resolver
            .resolve_toolset_permissions(toolset_ids, check_db_only)
            .await?)
    }
}
