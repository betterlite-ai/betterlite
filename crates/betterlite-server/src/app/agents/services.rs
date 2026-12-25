pub mod a2a_lookup;
pub mod access_groups;
pub mod agent_table;
pub mod callers;
pub mod grants;
pub mod targets;
mod tests;

use std::sync::Arc;

use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroups;
use betterlite_auth::agent_permission_handler::AgentGrants;
use betterlite_auth::agent_store::AgentIdentityStore;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;

use self::access_groups::ServerAccessGroupReads;
use self::agent_table::ServerAgentTable;
use self::callers::ServerCallerReads;
use self::grants::ServerGrantSources;
use self::targets::identity_store;
use crate::app::callbacks::catalog::prometheus::teams::team_lookup;
use crate::registry_read_through::resyncs::AgentResync;
use crate::shared_ports::agents::{ProxyDbObjects, RegistryAgentSync, SharedAgents};
use crate::state::end_user_identity::{ResolverSettings, user_lookup};
use crate::state::shared::Shared;

// the resync behind shared.agents' read-through, the one of the process
pub type SharedResync = AgentResync<RegistryAgentSync, ProxyDbObjects>;
pub type SharedAccessGroups = ServerAccessGroupReads<SharedResync>;
pub type SharedGrants = AgentGrants<SharedAccessGroups, ServerAgentTable, SharedAccessGroups>;

// the agent ports every agent check shares; B4780's resolver joins them once B8621's human sources exist
#[derive(Clone)]
pub struct AgentServices {
    pub agents: Arc<SharedAgents>,
    // resolve_managed_agent builds no store without a database client
    pub store: Option<AgentIdentityStore>,
    pub access_groups: SharedAccessGroups,
    pub callers: ServerCallerReads,
    pub grants: ServerGrantSources<SharedGrants, SharedAccessGroups>,
}

impl AgentServices {
    // None only when the user lookup's redaction patterns fail to build
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Option<Self> {
        let settings = ResolverSettings {
            registry: config.sections.end_user_registry.clone(),
            cache: config.sections.auth_cache,
            deadline_seconds: config.sections.database_failures.deadline_seconds,
            defaults: config
                .sections
                .auth_user_lookup
                .default_internal_user_params
                .clone(),
        };
        let teams = Arc::new(team_lookup(config, shared, &settings));
        let routed = shared.db.clone().map(RoutedStores::writer_only);
        let tasks = &shared.http.tracker;
        let users = user_lookup(routed.as_ref(), &shared.auth_cache, &settings, tasks)?;
        let agents = Arc::clone(&shared.agents);
        let access_groups = ServerAccessGroupReads {
            registry: Arc::clone(&agents.registry),
            read_through: Arc::clone(&agents.read_through),
            has_database: shared.db.is_some(),
            teams: Arc::clone(&teams),
        };
        Some(Self {
            store: identity_store(shared),
            grants: grant_sources(&access_groups, &teams, shared),
            callers: ServerCallerReads { teams, users },
            access_groups,
            agents,
        })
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
