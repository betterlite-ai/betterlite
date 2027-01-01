mod permissions;
pub(in crate::app::mcp) mod registry;
mod tests;
use self::registry::union;
use super::{Gateway, admission::Users};
use crate::app::agents::services::SharedAccessGroups;
use crate::app::mcp::{core::McpCore, toolsets::cache::AuthToolsetCache};
use crate::state::{
    central_auth_checks::CentralPorts,
    shared::{Shared, shared_stores},
};
use betterlite_auth::admitted_user::{AdmittedUserReload, TeamLimits};
use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroups;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_tenant_budgets::TenantAdmission;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_auth::build_effective_auth_contexts;
use betterlite_auth::team_budget_admission::TeamAdmission;
use betterlite_config::sections::mcp_toolset_storage::sql::MCPToolsetRepository;
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_mcp::access::{AccessSettings, McpAccess, TeamRpmLimits};
use betterlite_mcp::allowed_union::{UnionError, UnionSettings};
use betterlite_mcp::ceilings::{Ceilings, live::LiveCeilingReads};
use betterlite_mcp::registry::{resolution::ServerAccessCheck, servers::ServerRegistry};
use betterlite_mcp::server_grants::{ServerGrants, db_reads::DbGrantReads};
use betterlite_mcp::ui_session::{ContextServers, SessionReadError, UiSession, UiSessionError};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::mcp::{
    credential_write::access::ServerAccess, management_server_access::AccessibleServerSources,
    source_reads::LiveAccessReads, tool_session_reads::LiveSessionReads,
};
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use std::fmt::Display;
use std::sync::Arc;
fn read<Value, Fault>(result: Result<Value, Fault>) -> Result<Value, UnionError>
where
    Fault: Display,
{
    match result {
        Ok(value) => Ok(value),
        Err(error) => Err(UnionError::Failed(error.to_string())),
    }
}
pub(super) struct Access {
    gateway: Gateway,
    groups: SharedAccessGroups,
    registry: Arc<McpRegistry>,
    stores: Option<RoutedStores>,
    cache: AuthToolsetCache,
    settings: AccessSettings,
    union: UnionSettings,
}
impl Access {
    pub(super) fn build(
        core: &McpCore,
        config: &Config,
        shared: &Shared,
        groups: SharedAccessGroups,
        gateway: &Gateway,
    ) -> Self {
        Self {
            gateway: gateway.clone(),
            groups,
            registry: Arc::clone(&core.registry),
            stores: shared_stores(shared),
            cache: AuthToolsetCache {
                cache: Arc::clone(&shared.auth_cache),
            },
            settings: config.sections.mcp_access_requirements.clone(),
            union: UnionSettings {
                respects_scope: config.sections.mcp_allow_all_scope.respects_scope,
                toolset_ttl_secs: core.settings.toolset_ttl_secs,
            },
        }
    }
    fn rows(&self) -> Option<McpTableStore<'_>> {
        let client = self.stores.as_ref()?.client();
        let publish = redis_config_change_publisher(None);
        McpTableStore::new(Some(client), publish).ok()
    }
}
#[derive(Clone)]
pub struct LiveAccessibleSources {
    pub(super) access: Arc<Access>,
    pub(super) users: Users,
}
pub struct LiveServerAccess(pub(super) LiveAccessibleSources);
pub(in crate::app::mcp) struct Snapshot<'sources> {
    sources: &'sources LiveAccessibleSources,
    ports: Arc<CentralPorts>,
    depth: i64,
    registry: ServerRegistry,
    rows: Option<McpTableStore<'sources>>,
    pub(in crate::app::mcp) tools: Option<MCPToolsetRepository<'sources>>,
}
impl LiveAccessibleSources {
    pub(in crate::app::mcp) async fn snapshot(&self) -> Result<Snapshot<'_>, UnionError> {
        let access = &self.access;
        let unavailable = || UnionError::Failed("MCP access unavailable".to_owned());
        let state = access.gateway.server().ok_or_else(unavailable)?;
        let ports = Gateway::ports(&state).ok_or_else(unavailable)?;
        let tools = access.stores.as_ref().map(|stores| MCPToolsetRepository {
            client: Some(stores.client()),
            publish: redis_config_change_publisher(None),
        });
        Ok(Snapshot {
            sources: self,
            ports,
            depth: state.auth_model_patterns.max_recurse_depth,
            registry: registry::snapshot(&access.registry).await,
            rows: access.rows(),
            tools,
        })
    }
}
// Budget checks borrow their model view. Keep these borrows local to one operation.
pub(in crate::app::mcp) struct View<'data> {
    data: &'data Snapshot<'data>,
    team: TeamAdmission<'data>,
    org: TenantAdmission<'data>,
}
impl Snapshot<'_> {
    pub(in crate::app::mcp) fn models(&self) -> ModelAccessContext<'_> {
        let collab = &self.ports.collaborators;
        ModelAccessContext {
            view: Some(collab.view.as_ref()),
            global_model_aliases: &collab.global_model_aliases,
            compaction: None,
            provider: collab.provider.as_ref(),
            max_recurse_depth: self.depth,
        }
    }
    pub(in crate::app::mcp) fn view<'data>(
        &'data self,
        models: &'data ModelAccessContext<'data>,
    ) -> View<'data> {
        let collab = &self.ports.collaborators;
        View {
            data: self,
            team: self.ports.member_checks.admission(models),
            org: TenantAdmission {
                reader: collab.spend.as_ref(),
                alerts: Some(collab.tenant_alerts.as_ref()),
            },
        }
    }
}
type Scope<'view> = &'view View<'view>;
type Grants<'view> = DbGrantReads<'view, Scope<'view>, Scope<'view>>;
type Session<'view> = UiSession<
    LiveAccessReads<'view, Scope<'view>, SharedAccessGroups>,
    Scope<'view>,
    Grants<'view>,
    LiveCeilingReads<Grants<'view>, SharedAccessGroups, Scope<'view>, Scope<'view>>,
    AdmittedUserReload<Users, LiveAccessibleSources>,
    LiveSessionReads<Scope<'view>>,
    Users,
>;
impl View<'_> {
    fn grants(&self) -> ServerGrants<Grants<'_>> {
        let sources = self.data.sources;
        ServerGrants {
            reads: DbGrantReads {
                permissions: self,
                registry: self,
                teams: &sources.users.teams,
                users: &sources.users.lookup,
                servers: &sources.access.registry.servers,
                server_rows: sources.access.rows(),
            },
        }
    }
    pub(in crate::app::mcp) fn session(&self) -> Session<'_> {
        let sources = self.data.sources;
        let access = &sources.access;
        let groups = || AgentAccessGroups {
            reads: access.groups.clone(),
        };
        let reads = LiveAccessReads {
            teams: &sources.users.teams,
            team_budget: &self.team,
            org_budget: &self.org,
            organizations: Some(&self.data.ports.org),
            permissions: self,
            managed_ceilings: groups(),
        };
        let ceilings = LiveCeilingReads {
            grants: self.grants(),
            groups: groups(),
            expansion: self,
            marks: self,
        };
        UiSession {
            access: McpAccess {
                settings: access.settings.clone(),
                reads,
                registry: self,
                grants: self.grants(),
                ceilings: Ceilings { reads: ceilings },
                human: AdmittedUserReload {
                    users: sources.users.clone(),
                    team_limits: sources.clone(),
                },
            },
            reads: LiveSessionReads { permissions: self },
            teams: sources.users.clone(),
        }
    }
}
impl TeamLimits for LiveAccessibleSources {
    async fn team_rpm_limits(&self, auth: &UserAPIKeyAuth) -> Option<TeamRpmLimits> {
        let data = self.snapshot().await.ok()?;
        let models = data.models();
        let view = data.view(&models);
        let session = view.session();
        Box::pin(session.access.admitted_subject_team_rpm_limits(auth)).await
    }
}
impl AccessibleServerSources for LiveAccessibleSources {
    type Error = UnionError;
    async fn effective_auth_contexts(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Vec<UserAPIKeyAuth>, Self::Error> {
        let human = AdmittedUserReload {
            users: self.users.clone(),
            team_limits: self.clone(),
        };
        Ok(build_effective_auth_contexts(auth, &self.users, &human).await)
    }
    async fn allowed_server_tables(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Vec<McpServerTable>, Self::Error> {
        let data = self.snapshot().await?;
        let models = data.models();
        Box::pin(union(&data.view(&models)).allowed_tables(Some(auth))).await
    }
}
impl ContextServers for LiveAccessibleSources {
    async fn allowed_servers(&self, auth: &UserAPIKeyAuth) -> Result<Vec<String>, UiSessionError> {
        let failed = |error: UnionError| SessionReadError::Failed(error.to_string());
        let data = self.snapshot().await.map_err(failed)?;
        let models = data.models();
        let view = data.view(&models);
        let servers = union(&view);
        Ok(Box::pin(servers.allowed_servers(Some(auth), None))
            .await
            .map_err(failed)?)
    }
}
impl ServerAccess for LiveAccessibleSources {
    async fn can_access(
        &self,
        auth: &UserAPIKeyAuth,
        server_id: &str,
    ) -> Result<bool, UiSessionError> {
        let data = self
            .snapshot()
            .await
            .map_err(|error| SessionReadError::Failed(error.to_string()))?;
        let models = data.models();
        let view = data.view(&models);
        let session = view.session();
        Box::pin(session.can_access_mcp_server(auth, server_id, self)).await
    }
}
impl ServerAccessCheck for LiveServerAccess {
    type Error = UiSessionError;
    async fn can_access(
        &self,
        auth: &UserAPIKeyAuth,
        server_id: &str,
    ) -> Result<bool, Self::Error> {
        self.0.can_access(auth, server_id).await
    }
}
