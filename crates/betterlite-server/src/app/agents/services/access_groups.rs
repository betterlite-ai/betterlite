use std::sync::Arc;

use betterlite_auth::agent_access_groups::reads::AccessGroupReads;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::auth_team_lookup::access::get_access_object;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_db::resource_rows::access_group::AccessGroupTable;

use crate::registry_read_through::lookup::{AgentLookup, get_agent_with_read_through};
use crate::shared_ports::agents::SharedAgents;

// B4778's reads over the process's one agent registry and read-through, and B737's access group lookup
#[derive(Clone)]
pub struct ServerAccessGroupReads {
    pub agents: Arc<SharedAgents>,
    // prisma_client is not None: shared.db is Some
    pub has_database: bool,
    pub teams: Arc<TeamLookup>,
}

impl AgentLookup for ServerAccessGroupReads {
    fn by_id_or_name(&self, key: &str) -> Option<AgentResponse> {
        let registry = &self.agents.registry;
        registry
            .get_agent_by_id(key)
            .or_else(|| registry.get_agent_by_name(key))
    }
}

impl AccessGroupReads for ServerAccessGroupReads {
    fn has_database(&self) -> bool {
        self.has_database
    }

    async fn agent_access_group_ids(&self, agent_id: &str) -> Vec<String> {
        let found = get_agent_with_read_through(self, &self.agents.read_through, agent_id).await;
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
