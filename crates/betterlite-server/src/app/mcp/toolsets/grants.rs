mod permissions;
mod registry;
mod tests;
mod union;

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::admitted_user::AdmittedUserReload;
use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroups;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_tenant_budgets::TenantAdmission;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::team_budget_admission::TeamAdmission;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_mcp::access::McpAccess;
use betterlite_mcp::ceilings::Ceilings;
use betterlite_mcp::ceilings::live::LiveCeilingReads;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_grants::ServerGrants;
use betterlite_mcp::server_grants::db_reads::DbGrantReads;
use betterlite_mcp::ui_session::UiSession;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::mcp::source_reads::LiveAccessReads;
use betterlite_server_mcp::mcp::tool_session_reads::LiveSessionReads;
use betterlite_server_mcp::mcp_toolsets_and_sessions::ports::GrantedToolsetIds;

use super::cache::AuthToolsetCache;
use super::store::ToolsetStore;
use crate::app::agents::services::SharedAccessGroups;
use crate::app::mcp::identity::Callers;
use crate::app::mcp::identity::access::LiveAccessibleSources;
use crate::app::mcp::identity::admission::Users;
use crate::app::mcp::state::McpState;
use crate::state::ServerState;
use crate::state::central_auth_checks::CentralPorts;
use crate::state::central_auth_checks::collaborators::CheckCollaborators;
use crate::state::shared::shared_stores;

pub(super) struct Grants {
    pub(super) store: Arc<ToolsetStore>,
    state: Arc<ServerState>,
    pub(super) cache: AuthToolsetCache,
}

struct Inputs<'request> {
    grants: &'request Grants,
    ports: Arc<CentralPorts>,
    callers: Arc<Callers>,
    users: &'request UserLookup,
    registry: ServerRegistry,
}

struct Policy<'request> {
    input: &'request Inputs<'request>,
    team: TeamAdmission<'request>,
    org: TenantAdmission<'request>,
}

type Reads<'view> = &'view Policy<'view>;
type Database<'view> = DbGrantReads<'view, Reads<'view>, Reads<'view>>;
type Access<'view> = McpAccess<
    LiveAccessReads<'view, Reads<'view>, SharedAccessGroups>,
    Reads<'view>,
    Database<'view>,
    LiveCeilingReads<Database<'view>, SharedAccessGroups, Reads<'view>, Reads<'view>>,
    AdmittedUserReload<Users, LiveAccessibleSources>,
>;

#[async_trait]
impl GrantedToolsetIds for Grants {
    async fn granted_toolset_ids(&self, auth: &UserAPIKeyAuth) -> BTreeSet<String> {
        let Some(input) = self.inputs().await else {
            tracing::warn!("MCP toolset grant readers unavailable");
            return BTreeSet::new();
        };
        let models = input.models();
        let policy = input.policy(&models);
        let session = UiSession {
            access: policy.access_checks(),
            reads: LiveSessionReads {
                permissions: &policy,
            },
            teams: input.callers.users.clone(),
        };
        Box::pin(session.granted_toolset_ids(auth)).await
    }
}

impl Grants {
    pub(super) fn new(state: &Arc<ServerState>) -> Self {
        let shared = &state.shared;
        Self {
            state: Arc::clone(state),
            cache: AuthToolsetCache {
                cache: Arc::clone(&shared.auth_cache),
            },
            store: Arc::new(ToolsetStore {
                db: shared.db.clone(),
                availability: Arc::new(Availability::default()),
                publish: redis_config_change_publisher(shared.redis.usage.clone()),
            }),
        }
    }

    async fn inputs(&self) -> Option<Inputs<'_>> {
        let state = &self.state;
        let ports = state.virtual_key_auth.central_ports.install(
            state,
            || shared_stores(&state.shared),
            &state.auth_key_lookup.tasks,
        )?;
        let mcp = McpState::shared(state);
        let callers = Arc::clone(mcp.identity.callers.as_ref().ok()?);
        // DbGrantReads takes the concrete lookup behind the agent caller service.
        let agents = &state.jwt_team_authorization.agents;
        let users = agents.callers.users.as_deref()?;
        // Name expansion is synchronous and must not hold the registry lock across the policy reads.
        let servers = state
            .shared
            .mcp_registry
            .servers
            .read()
            .await
            .get_registry()
            .into_iter()
            .cloned()
            .collect();
        let public = &state.config.sections.public_discovery;
        let settings = RegistrySettings {
            public_mcp_servers: public.public_mcp_servers.clone().unwrap_or_default(),
            public_hub_strict: public.public_mcp_hub_strict,
            internal_ip_ranges: None,
        };
        Some(Inputs {
            grants: self,
            ports,
            callers,
            users,
            registry: ServerRegistry::new(settings, Vec::new(), servers),
        })
    }
}

impl Inputs<'_> {
    fn models(&self) -> ModelAccessContext<'_> {
        let CheckCollaborators {
            view,
            provider,
            global_model_aliases,
            ..
        } = self.ports.collaborators.as_ref();
        ModelAccessContext {
            view: Some(view.as_ref()),
            global_model_aliases,
            compaction: None,
            provider: provider.as_ref(),
            max_recurse_depth: self.grants.state.auth_model_patterns.max_recurse_depth,
        }
    }

    fn policy<'view>(&'view self, models: &'view ModelAccessContext<'view>) -> Policy<'view> {
        let ports = &self.ports;
        let org = TenantAdmission {
            reader: ports.collaborators.spend.as_ref(),
            alerts: Some(ports.collaborators.tenant_alerts.as_ref()),
        };
        Policy {
            input: self,
            team: ports.member_checks.admission(models),
            org,
        }
    }
}

impl Policy<'_> {
    fn server_rows(&self) -> Option<McpTableStore<'_>> {
        let repo = self.input.grants.store.repository();
        let stores = self.input.grants.state.shared.routed_db.as_ref();
        let client = stores.map(RoutedStores::client).or(repo.client);
        McpTableStore::new(client, repo.publish).ok()
    }

    fn server_grants(&self) -> ServerGrants<Database<'_>> {
        let input = self.input;
        ServerGrants {
            reads: DbGrantReads {
                permissions: self,
                registry: self,
                teams: &input.ports.team_lookup,
                users: input.users,
                servers: &input.grants.state.shared.mcp_registry.servers,
                server_rows: self.server_rows(),
            },
        }
    }

    fn access_checks(&self) -> Access<'_> {
        let ports = &self.input.ports;
        let state = &self.input.grants.state;
        let groups = || AgentAccessGroups {
            reads: state.jwt_team_authorization.agents.access_groups.clone(),
        };
        let callers = &self.input.callers;
        McpAccess {
            settings: state.config.sections.mcp_access_requirements.clone(),
            reads: LiveAccessReads {
                teams: &ports.team_lookup,
                team_budget: &self.team,
                org_budget: &self.org,
                organizations: Some(&ports.org),
                permissions: self,
                managed_ceilings: groups(),
            },
            registry: self,
            grants: self.server_grants(),
            ceilings: Ceilings {
                reads: LiveCeilingReads {
                    grants: self.server_grants(),
                    groups: groups(),
                    expansion: self,
                    marks: self,
                },
            },
            human: AdmittedUserReload {
                users: callers.users.clone(),
                team_limits: callers.sources.as_ref().clone(),
            },
        }
    }
}
