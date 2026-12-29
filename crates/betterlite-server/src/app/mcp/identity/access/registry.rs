use super::{AuthToolsetCache, Scope, View, read};
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use betterlite_config::sections::mcp_toolset_storage::sql::MCPToolsetRepository;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_mcp::access::{AccessReadError, RegistryReads, ServerAccess, ToolsetScope};
use betterlite_mcp::allowed_union::{
    GrantSource, ServerUnion, UnionError, toolsets::ToolsetPermissions as _,
};
use betterlite_mcp::ceilings::{
    live::{AdmissionMarkReads, ExpansionReads},
    reads::AdmissionMarks,
    user::UserCeilings as _,
};
use betterlite_mcp::registry::{
    permissions::PermissionExpansion as _,
    servers::{RegistrySettings, ServerRegistry},
    table::ServerTables as _,
    tool_owner::ToolOwnerLookups as _,
};
use betterlite_mcp::server_grants::{RegistryGrantReads, ToolGrants};
use betterlite_server_mcp::mcp::union_reads::LiveUnionReads;
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use std::future::ready;
use std::sync::PoisonError;
// Release the registry lock before grant reads can reacquire it behind a queued writer.
pub(in crate::app::mcp) async fn snapshot(registry: &McpRegistry) -> ServerRegistry {
    let live = registry.servers.read().await;
    let mut config = Vec::new();
    let mut database = Vec::new();
    for server in live.get_registry() {
        if live.is_config_declared_server(&server.fields.server_id) {
            config.push(server.clone());
        }
        if !live.server_table(server).is_config.0 {
            database.push(server.clone());
        }
    }
    // The transport filters by client IP when resolving a server. The union looks up ids without one.
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    ServerRegistry::new(settings, config, database)
}
type Reads<'view> = LiveUnionReads<'view, McpTableStore<'view>, MCPToolsetRepository<'view>>;
pub(in crate::app::mcp) fn union(
    view: Scope<'_>,
) -> ServerUnion<'_, Reads<'_>, Scope<'_>, AuthToolsetCache> {
    let data = view.data;
    let access = &data.sources.access;
    ServerUnion {
        settings: access.union.clone(),
        registry: &data.registry,
        reads: LiveUnionReads {
            submitted: data.rows.as_ref(),
            toolsets: data.tools.as_ref(),
        },
        grants: view,
        cache: access.cache.clone(),
    }
}
impl GrantSource for &View<'_> {
    async fn managed_servers(
        &self,
        auth: Option<&UserAPIKeyAuth>,
    ) -> Result<Vec<String>, UnionError> {
        let Some(agent) = auth else {
            return Ok(Vec::new());
        };
        read(self.session().access.managed_agent_servers(agent).await)
    }
    async fn access(&self, auth: Option<&UserAPIKeyAuth>) -> Result<ServerAccess, UnionError> {
        read(self.session().access.server_access(auth, false).await)
    }
    async fn admin_unscoped(&self, auth: Option<&UserAPIKeyAuth>) -> Result<bool, UnionError> {
        let session = self.session();
        Ok(session.access.ceilings.admin_view_unscoped(auth).await)
    }
}
impl RegistryReads for &View<'_> {
    fn expand_permission_list(&self, names: &[String]) -> Result<Vec<String>, AccessReadError> {
        Ok(self.data.registry.expand_permission_list(names))
    }
    async fn resolve_toolset_scope(
        &self,
        ids: &[String],
        fresh: bool,
    ) -> Result<ToolsetScope, AccessReadError> {
        union(self)
            .resolve_toolset_permissions(ids, fresh)
            .await
            .map_err(|error| AccessReadError::Failed(error.to_string()))
    }
    fn server_id_for_tool(&self, name: &str) -> Result<Option<String>, AccessReadError> {
        let data = self.data;
        let live = &data.sources.access.registry;
        let owners = live.owners.read().unwrap_or_else(PoisonError::into_inner);
        Ok(data
            .registry
            .server_for_tool_name(name, &owners, &live.prefixes, &live.parts.stdio)
            .map(|server| server.fields.server_id.clone()))
    }
}
impl RegistryGrantReads for &View<'_> {
    fn expand_permission_list(
        &self,
        identifiers: &[String],
    ) -> impl Future<Output = Vec<String>> + Send {
        ready(ExpansionReads::expand_permission_list(self, identifiers))
    }
    fn expand_tool_permissions(
        &self,
        tool_permissions: Option<&ToolGrants>,
    ) -> impl Future<Output = ToolGrants> + Send {
        let expanded = ExpansionReads::expand_tool_permissions(self, tool_permissions);
        ready(expanded)
    }
    fn registry_server_ids(&self) -> impl Future<Output = Vec<String>> + Send {
        let servers = self.data.registry.get_registry();
        let ids = servers
            .into_iter()
            .map(|server| server.fields.server_id.clone());
        ready(ids.collect::<Vec<_>>())
    }
}
impl ExpansionReads for &View<'_> {
    fn expand_permission_list(&self, identifiers: &[String]) -> Vec<String> {
        self.data.registry.expand_permission_list(identifiers)
    }
    fn expand_tool_permissions(&self, tool_permissions: Option<&ToolGrants>) -> ToolGrants {
        self.data.registry.expand_tool_permissions(tool_permissions)
    }
}
impl AdmissionMarkReads for &View<'_> {
    fn admission_marks(&self, auth: &UserAPIKeyAuth) -> AdmissionMarks {
        AdmissionMarks {
            admitted_user_subject: key_identity(auth).mcp_admitted_user_subject,
            explicit_grants_only: source_identity(auth).mcp_explicit_grants_only,
        }
    }
}
