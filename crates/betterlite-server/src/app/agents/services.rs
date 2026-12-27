pub mod a2a_lookup;
pub mod access_groups;
pub mod agent_table;
pub mod callers;
pub mod grants;
pub mod humans;
pub mod targets;
pub(crate) mod tests;

use std::sync::Arc;

use betterlite_auth::admitted_user::AdmittedUserReload;
use betterlite_auth::agent_access::resolver::AgentAccessResolver;
use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroups;
use betterlite_auth::agent_permission_handler::AgentGrants;
use betterlite_auth::agent_store::AgentIdentityStore;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_config::types::Config;

use self::access_groups::ServerAccessGroupReads;
use self::agent_table::ServerAgentTable;
use self::callers::ServerCallerReads;
use self::grants::ServerGrantSources;
use self::humans::ServerHumanSources;
use self::targets::{StoreTargets, identity_store};
use super::auth_ports::subjects::DelegatedSubjects;
use super::auth_ports::subjects::reads::{AgentOnly, SubjectReads};
use crate::app::callbacks::catalog::prometheus::teams::team_lookup;
use crate::registry_read_through::resyncs::AgentResync;
use crate::shared_ports::agents::{ProxyDbObjects, RegistryAgentSync, SharedAgents};
use crate::state::central_auth_checks::CentralPorts;
use crate::state::end_user_identity::{ResolverSettings, user_lookup};
use crate::state::shared::{Shared, shared_stores};

// the resync behind shared.agents' read-through, the one of the process
pub type SharedResync = AgentResync<RegistryAgentSync, ProxyDbObjects>;
pub type SharedAccessGroups = ServerAccessGroupReads<SharedResync>;
pub type SharedGrants = AgentGrants<SharedAccessGroups, ServerAgentTable, SharedAccessGroups>;

pub type ServerAccess = AgentAccessResolver<
    ServerGrantSources<SharedGrants, SharedAccessGroups>,
    StoreTargets,
    ServerHumanSources,
>;

pub(crate) type DelegatedAccess = AgentAccessResolver<
    ServerGrantSources<SharedGrants, SharedAccessGroups>,
    StoreTargets,
    DelegatedSubjects,
>;

#[derive(Clone)]
pub struct AgentServices {
    pub access: Arc<ServerAccess>,
    pub agents: Arc<SharedAgents>,
    // resolve_managed_agent builds no store without a database client
    pub store: Option<AgentIdentityStore>,
    pub access_groups: SharedAccessGroups,
    pub callers: ServerCallerReads,
    pub grants: ServerGrantSources<SharedGrants, SharedAccessGroups>,
}

impl AgentServices {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let settings = ResolverSettings::new(config, shared);
        let teams = Arc::new(team_lookup(config, shared, &settings));
        let routed = shared_stores(shared);
        let users = user_lookup(
            routed.as_ref(),
            &shared.auth_cache,
            &settings,
            &shared.http.tracker,
        );
        let agents = Arc::clone(&shared.agents);
        let access_groups = ServerAccessGroupReads {
            registry: Arc::clone(&agents.registry),
            read_through: Arc::clone(&agents.read_through),
            has_database: shared.db.is_some(),
            teams: Arc::clone(&teams),
        };
        let store = identity_store(shared);
        let grants = grant_sources(&access_groups, &teams, shared);
        let callers = ServerCallerReads::new(teams, users);
        let access = Arc::new(AgentAccessResolver {
            registry: Arc::clone(&agents.registry),
            grants: grants.clone(),
            targets: StoreTargets {
                store: store.clone(),
            },
            humans: ServerHumanSources::new(config, shared, &callers, &access_groups),
        });
        Self {
            access,
            agents,
            store,
            access_groups,
            callers,
            grants,
        }
    }

    // The JWT composition supplies the same live budget checks that gate a key pinned to the team.
    pub(crate) fn delegated_access(
        &self,
        central: &CentralPorts,
        max_recurse_depth: i64,
    ) -> Option<Arc<DelegatedAccess>> {
        let store = self.store.as_ref()?;
        let reads = SubjectReads::new(
            Arc::clone(self.callers.users.as_ref()?),
            Arc::clone(&self.callers.teams),
        );
        let humans = DelegatedSubjects {
            reload: AdmittedUserReload {
                users: reads,
                team_limits: AgentOnly,
            },
            checks: Arc::clone(&central.collaborators),
            organizations: Arc::clone(&central.org),
            max_recurse_depth,
        };
        Some(Arc::new(AgentAccessResolver {
            registry: Arc::clone(&self.agents.registry),
            grants: self.grants.clone(),
            targets: StoreTargets {
                store: Some(store.clone()),
            },
            humans,
        }))
    }
}

// B4779's AgentGrants built once: the ceilings, the unified groups and the managed ceilings all read the same groups
fn grant_sources(
    access_groups: &SharedAccessGroups,
    teams: &Arc<TeamLookup>,
    shared: &Shared,
) -> ServerGrantSources<SharedGrants, SharedAccessGroups> {
    let grants = AgentGrants::new(
        Arc::clone(&access_groups.registry),
        AgentAccessGroups {
            reads: access_groups.clone(),
        },
        Arc::clone(teams),
        Some(access_groups.clone()),
        ServerAgentTable {
            database: shared.db.clone(),
        },
    );
    ServerGrantSources {
        grants: Arc::new(grants),
        ceilings: Arc::new(AgentAccessGroups {
            reads: access_groups.clone(),
        }),
    }
}
