use std::collections::{BTreeMap, BTreeSet};

use betterlite_server_management::access_group_read::database::AccessGroupReadDatabase;
use betterlite_server_management::access_group_read::protocols::error::AccessGroupStoreError;
use betterlite_server_management::access_group_read::protocols::records::{
    AccessGroupRecord, TeamRecord,
};
use betterlite_server_management::access_group_read::protocols::tables::TeamWhere;
use betterlite_server_management::management_display_names::{DisplayNameError, DisplayNameStore};

// The rows the call hands in, read exactly the way B10056's Postgres tables would
pub(super) struct FakeDatabase {
    pub(super) groups: Vec<AccessGroupRecord>,
    pub(super) teams: Vec<TeamRecord>,
}

impl AccessGroupReadDatabase for FakeDatabase {
    async fn list_newest_first(&self) -> Result<Vec<AccessGroupRecord>, AccessGroupStoreError> {
        let mut groups = self.groups.clone();
        groups.sort_by(|left, right| right.created_at.cmp(&left.created_at));
        Ok(groups)
    }

    async fn find_by_id(
        &self,
        access_group_id: &str,
    ) -> Result<Option<AccessGroupRecord>, AccessGroupStoreError> {
        Ok(self
            .groups
            .iter()
            .find(|group| group.access_group_id == access_group_id)
            .cloned())
    }

    async fn find_teams(
        &self,
        filter: &TeamWhere,
    ) -> Result<Vec<TeamRecord>, AccessGroupStoreError> {
        match filter {
            TeamWhere::CarryingAnyOrIdIn { groups, ids } => Ok(self
                .teams
                .iter()
                .filter(|team| {
                    team.access_group_ids
                        .as_deref()
                        .unwrap_or_default()
                        .iter()
                        .any(|group_id| groups.contains(group_id))
                        || ids.contains(&team.team_id)
                })
                .cloned()
                .collect()),
            TeamWhere::IdIn(_) | TeamWhere::CarryingAny(_) => {
                Err(AccessGroupStoreError::RecordNotFound)
            }
        }
    }
}

// The display-name batches B1645 runs, answered from the call's own rows
#[derive(Default)]
pub(super) struct FakeNameStore {
    pub(super) mcp: BTreeMap<String, String>,
    pub(super) agents: BTreeMap<String, String>,
    pub(super) keys: BTreeMap<String, String>,
}

impl DisplayNameStore for FakeNameStore {
    async fn mcp_server_names(
        &self,
        ids: BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, DisplayNameError> {
        Ok(ids
            .iter()
            .filter_map(|id| self.mcp.get(id).map(|name| (id.clone(), name.clone())))
            .collect())
    }

    async fn agent_names(
        &self,
        ids: BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, DisplayNameError> {
        Ok(ids
            .iter()
            .filter_map(|id| self.agents.get(id).map(|name| (id.clone(), name.clone())))
            .collect())
    }

    async fn key_names(
        &self,
        ids: BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, DisplayNameError> {
        Ok(ids
            .iter()
            .filter_map(|id| self.keys.get(id).map(|name| (id.clone(), name.clone())))
            .collect())
    }
}
