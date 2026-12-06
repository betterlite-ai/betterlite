use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};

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
    fn list_newest_first(
        &self,
    ) -> impl Future<Output = Result<Vec<AccessGroupRecord>, AccessGroupStoreError>> + Send {
        let mut groups = self.groups.clone();
        groups.sort_by_key(|group| Reverse(group.created_at));
        ready(Ok(groups))
    }

    fn find_by_id(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<Option<AccessGroupRecord>, AccessGroupStoreError>> + Send {
        ready(Ok(self
            .groups
            .iter()
            .find(|group| group.access_group_id == access_group_id)
            .cloned()))
    }

    fn find_teams(
        &self,
        filter: &TeamWhere,
    ) -> impl Future<Output = Result<Vec<TeamRecord>, AccessGroupStoreError>> + Send {
        ready(match filter {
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
        })
    }
}

// The display-name batches B1645 runs, answered from the call's own rows
#[derive(Default)]
pub(super) struct FakeNameStore {
    pub(super) mcp: BTreeMap<String, String>,
    pub(super) agents: BTreeMap<String, String>,
    pub(super) keys: BTreeMap<String, String>,
}

// Every batch answers from its own map; only the category differs
macro_rules! name_batch {
    ($method:ident, $field:ident) => {
        fn $method(
            &self,
            ids: BTreeSet<String>,
        ) -> impl Future<Output = Result<BTreeMap<String, String>, DisplayNameError>> + Send {
            ready(Ok(ids
                .iter()
                .filter_map(|id| self.$field.get(id).map(|name| (id.clone(), name.clone())))
                .collect()))
        }
    };
}

impl DisplayNameStore for FakeNameStore {
    name_batch!(mcp_server_names, mcp);
    name_batch!(agent_names, agents);
    name_batch!(key_names, keys);
}
