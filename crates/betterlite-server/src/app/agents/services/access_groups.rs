use std::sync::Arc;

use betterlite_auth::agent_access_groups::reads::AccessGroupReads;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::auth_team_lookup::access::get_access_object;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_db::resource_rows::access_group::AccessGroupTable;

use crate::registry_read_through::lookup::{AgentLookup, get_agent_with_read_through};
use crate::registry_read_through::{RegistryReadThrough, Resync};

// B4778's reads over the process's one agent registry and read-through, and B737's access group lookup
pub struct ServerAccessGroupReads<Resyncs>
where
    Resyncs: Resync,
{
    pub registry: Arc<AgentRegistry>,
    pub read_through: Arc<RegistryReadThrough<Resyncs>>,
    // prisma_client is not None: shared.db is Some
    pub has_database: bool,
    pub teams: Arc<TeamLookup>,
}

// derive(Clone) would ask the resync itself to be Clone, while only the Arcs are copied
impl<Resyncs> Clone for ServerAccessGroupReads<Resyncs>
where
    Resyncs: Resync,
{
    fn clone(&self) -> Self {
        Self {
            registry: Arc::clone(&self.registry),
            read_through: Arc::clone(&self.read_through),
            has_database: self.has_database,
            teams: Arc::clone(&self.teams),
        }
    }
}

impl<Resyncs> AgentLookup for ServerAccessGroupReads<Resyncs>
where
    Resyncs: Resync,
{
    fn by_id_or_name(&self, key: &str) -> Option<AgentResponse> {
        self.registry
            .get_agent_by_id(key)
            .or_else(|| self.registry.get_agent_by_name(key))
    }
}

impl<Resyncs> AccessGroupReads for ServerAccessGroupReads<Resyncs>
where
    Resyncs: Resync,
{
    fn has_database(&self) -> bool {
        self.has_database
    }

    async fn agent_access_group_ids(&self, agent_id: &str) -> Vec<String> {
        let found = get_agent_with_read_through(self, self.read_through.as_ref(), agent_id).await;
        found
            .and_then(|agent| agent.access_group_ids)
            .unwrap_or_default()
    }

    async fn access_group(
        &self,
        access_group_id: &str,
        check_db_only: bool,
    ) -> Result<AccessGroupTable, TeamLookupError> {
        get_access_object(&self.teams, access_group_id, check_db_only).await
    }
}
