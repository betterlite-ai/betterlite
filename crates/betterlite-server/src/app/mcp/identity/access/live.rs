use std::sync::{Arc, Weak};

use betterlite_auth::admitted_user::AdmittedUserReload;
use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroups;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_tenant_budgets::TenantAdmission;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::team_budget_admission::TeamAdmission;
use betterlite_config::sections::mcp_toolset_storage::sql::MCPToolsetRepository;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_mcp::access::{AccessSettings, McpAccess};
use betterlite_mcp::allowed_union::{ServerUnion, UnionSettings};
use betterlite_mcp::ceilings::Ceilings;
use betterlite_mcp::ceilings::live::LiveCeilingReads;
use betterlite_mcp::registry::servers::ServerRegistry;
use betterlite_mcp::server_grants::ServerGrants;
use betterlite_mcp::server_grants::db_reads::DbGrantReads;
use betterlite_server_mcp::mcp::source_reads::LiveAccessReads;
use betterlite_server_mcp::mcp::union_reads::LiveUnionReads;
use tokio::sync::RwLockReadGuard;

use super::grants::AccessGrants;
use super::human::ServerTeamLimits;
use super::marks::ResolvedMarks;
use super::permissions::{PermissionReadError, ServerObjectPermissions};
use super::registry::{AccessRegistry, LiveRegistry, RegistryView};
use crate::app::agents::services::SharedAccessGroups;
use crate::app::agents::services::access_groups::ServerAccessGroupReads;
use crate::app::mcp::core::McpCore;
use crate::app::mcp::identity::admission::ServerUserReads;
use crate::app::mcp::toolsets::cache::AuthToolsetCache;
use crate::state::ServerState;
use crate::state::central_auth_checks::CentralPorts;

pub type AdmittedHuman = AdmittedUserReload<ServerUserReads, ServerTeamLimits>;
pub type ServerGrantReads<'view> = DbGrantReads<'view, ServerObjectPermissions, LiveRegistry>;
pub type ServerCeilings<'view> = LiveCeilingReads<
    ServerGrantReads<'view>,
    SharedAccessGroups,
    RegistryView<'view>,
    ResolvedMarks,
>;
pub type AccessView<'view> = McpAccess<
    LiveAccessReads<'view, ServerObjectPermissions, SharedAccessGroups>,
    AccessRegistry<'view>,
    ServerGrantReads<'view>,
    ServerCeilings<'view>,
    AdmittedHuman,
>;
pub type UnionRows<'view> =
    LiveUnionReads<'view, McpTableStore<'view>, MCPToolsetRepository<'view>>;
pub type UnionView<'view> =
    ServerUnion<'view, UnionRows<'view>, AccessGrants<'view>, AuthToolsetCache>;

// McpIdentity's access root: the owned handles every per-call McpAccess, UiSession and ServerUnion borrow from
pub struct LiveAccess {
    // weak, since the MCP state lives inside the server state it reads
    pub state: Weak<ServerState>,
    pub core: McpCore,
    pub settings: AccessSettings,
    pub union: UnionSettings,
    pub permissions: ServerObjectPermissions,
    // get_user_object over user_api_key_cache: the grants' user read and the dashboard contexts' teams port
    pub users: Option<Arc<UserLookup>>,
    pub reload: ServerUserReads,
}

// one access check's lookups, tables and registry read, which the view borrows for the check's whole run
pub struct AccessParts<'live> {
    pub live: &'live Arc<LiveAccess>,
    pub state: Arc<ServerState>,
    pub central: Arc<CentralPorts>,
    pub users: &'live UserLookup,
    pub servers: RwLockReadGuard<'live, ServerRegistry>,
    pub rows: Option<McpTableStore<'live>>,
    pub toolsets: MCPToolsetRepository<'live>,
}

// B887's team budget and B752's organization budget, the two checks LiveAccessReads borrows
pub struct Budgets<'parts> {
    pub team: TeamAdmission<'parts>,
    pub tenant: TenantAdmission<'parts>,
}

impl LiveAccess {
    // the central ports install on first use, as the key lookup's own ports do
    pub async fn parts(self: &Arc<Self>) -> Result<AccessParts<'_>, PermissionReadError> {
        let state = self
            .state
            .upgrade()
            .ok_or(PermissionReadError::NotInstalled)?;
        let central = self.permissions.central()?;
        let users = self
            .users
            .as_deref()
            .ok_or(PermissionReadError::NotInstalled)?;
        Ok(AccessParts {
            live: self,
            state,
            central,
            users,
            servers: self.core.registry.servers.read().await,
            rows: self
                .core
                .credentials
                .as_deref()
                .and_then(|table| table.rows().ok()),
            toolsets: self.permissions.toolsets.repository(),
        })
    }
}

impl AccessParts<'_> {
    // the model context the central checks give team_max_budget_check, over the same member rule
    #[must_use]
    pub fn models(&self) -> ModelAccessContext<'_> {
        let rule = &self.central.member_checks;
        ModelAccessContext {
            view: rule.view.as_deref(),
            global_model_aliases: &rule.global_model_aliases,
            compaction: None,
            provider: rule
                .provider
                .as_deref()
                .unwrap_or(&UnresolvedProviderInference),
            max_recurse_depth: self.state.auth_model_patterns.max_recurse_depth,
        }
    }

    #[must_use]
    pub fn budgets<'parts>(
        &'parts self,
        models: &'parts ModelAccessContext<'parts>,
    ) -> Budgets<'parts> {
        let collaborators = &self.central.collaborators;
        Budgets {
            team: self.central.member_checks.admission(models),
            tenant: TenantAdmission {
                reader: collaborators.spend.as_ref(),
                alerts: Some(collaborators.tenant_alerts.as_ref()),
            },
        }
    }

    // B4671's McpAccess; its delegated human reloads through B10126 and reaches the team limits through a fresh view
    #[must_use]
    pub fn access<'parts>(&'parts self, budgets: &'parts Budgets<'parts>) -> AccessView<'parts> {
        let live = self.live;
        McpAccess {
            settings: live.settings.clone(),
            reads: LiveAccessReads {
                teams: &self.central.team_lookup,
                team_budget: &budgets.team,
                org_budget: &budgets.tenant,
                organizations: Some(self.central.org.as_ref()),
                permissions: live.permissions.clone(),
                managed_ceilings: AgentAccessGroups {
                    reads: self.access_groups(),
                },
            },
            registry: AccessRegistry {
                servers: &self.servers,
                owners: &live.core.registry.owners,
                prefixes: &live.core.registry.prefixes,
                stdio: &live.core.payload.stdio,
                permissions: &live.permissions,
            },
            grants: ServerGrants {
                reads: self.grant_reads(),
            },
            ceilings: Ceilings {
                reads: self.ceiling_reads(),
            },
            human: AdmittedUserReload {
                users: live.reload.clone(),
                team_limits: ServerTeamLimits {
                    access: Arc::clone(live),
                },
            },
        }
    }

    // B6591's union over the same registry read, with B4671 and B4670 behind its grant source
    #[must_use]
    pub fn union<'parts>(&'parts self, access: &'parts AccessView<'parts>) -> UnionView<'parts> {
        let permissions = &self.live.permissions;
        // LiveUnionReads reads toolsets only with a prisma client, as list_mcp_toolsets does
        let toolsets = permissions.database.as_ref().map(|_store| &self.toolsets);
        let reads = LiveUnionReads {
            submitted: self.rows.as_ref(),
            toolsets,
        };
        let registry: &ServerRegistry = &self.servers;
        let settings = self.live.union.clone();
        let cache = permissions.cache.clone();
        let grants = AccessGrants { access };
        ServerUnion {
            settings,
            registry,
            reads,
            grants,
            cache,
        }
    }

    // B4669's grants over B737's team and access group reads, B736's user read and B10078's server rows
    fn grant_reads(&self) -> ServerGrantReads<'_> {
        let live = self.live;
        DbGrantReads {
            permissions: live.permissions.clone(),
            registry: LiveRegistry {
                servers: Arc::clone(&live.core.registry.servers),
            },
            teams: &self.central.team_lookup,
            users: self.users,
            servers: &live.core.registry.servers,
            server_rows: live
                .core
                .credentials
                .as_deref()
                .and_then(|table| table.rows().ok()),
        }
    }

    // B4670's ceilings read the same grants, the agent groups, the held registry and the admission marks
    fn ceiling_reads(&self) -> ServerCeilings<'_> {
        LiveCeilingReads {
            grants: ServerGrants {
                reads: self.grant_reads(),
            },
            groups: AgentAccessGroups {
                reads: self.access_groups(),
            },
            expansion: RegistryView {
                servers: &self.servers,
            },
            marks: ResolvedMarks,
        }
    }

    // B4778's group reads over the process's agent registry and read-through and the central team lookup
    fn access_groups(&self) -> SharedAccessGroups {
        let agents = &self.state.shared.agents;
        ServerAccessGroupReads {
            registry: Arc::clone(&agents.registry),
            read_through: Arc::clone(&agents.read_through),
            has_database: self.state.shared.db.is_some(),
            teams: Arc::clone(&self.central.team_lookup),
        }
    }
}
