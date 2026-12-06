use std::future::{Future, ready};

use crate::access_group_read::protocols::records::{AccessGroupRecord, KeyRecord, TeamRecord};
use crate::access_group_read::protocols::tables::TeamWhere;

use crate::access_group_write::error::AccessGroupWriteError;
use crate::access_group_write::session::WriteSession;

use super::session::{FakeSession, lock_state};

// The lookup half of the fake session, split from the writes so each file stays small
impl WriteSession for FakeSession<'_> {
    fn find_by_id(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<Option<AccessGroupRecord>, AccessGroupWriteError>> + Send {
        let state = lock_state(self.state);
        let found = state
            .groups
            .iter()
            .find(|group| group.access_group_id == access_group_id)
            .cloned();
        ready(Ok(found))
    }

    fn find_by_name(
        &self,
        access_group_name: &str,
    ) -> impl Future<Output = Result<Option<AccessGroupRecord>, AccessGroupWriteError>> + Send {
        let state = lock_state(self.state);
        let found = state
            .groups
            .iter()
            .find(|group| group.access_group_name == access_group_name)
            .cloned();
        ready(Ok(found))
    }

    fn require_teams_exist(
        &self,
        team_ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        if team_ids.is_empty() {
            return ready(Ok(()));
        }
        let state = lock_state(self.state);
        let missing: Vec<&str> = team_ids
            .iter()
            .filter(|team_id| !state.teams.iter().any(|team| &team.team_id == *team_id))
            .map(String::as_str)
            .collect();
        if missing.is_empty() {
            return ready(Ok(()));
        }
        ready(Err(AccessGroupWriteError::UnknownTeams {
            team_ids: sorted_join(missing),
        }))
    }

    fn find_teams(
        &self,
        filter: &TeamWhere,
    ) -> impl Future<Output = Result<Vec<TeamRecord>, AccessGroupWriteError>> + Send {
        let state = lock_state(self.state);
        let found = state
            .teams
            .iter()
            .filter(|team| team_matches(team, filter))
            .cloned()
            .collect();
        ready(Ok(found))
    }

    fn find_keys_carrying(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<Vec<KeyRecord>, AccessGroupWriteError>> + Send {
        let state = lock_state(self.state);
        let found = state
            .keys
            .iter()
            .filter(|key| carries(&key.access_group_ids, access_group_id))
            .cloned()
            .collect();
        ready(Ok(found))
    }
}

pub(super) fn team_matches(team: &TeamRecord, filter: &TeamWhere) -> bool {
    match filter {
        TeamWhere::IdIn(ids) => ids.contains(&team.team_id),
        TeamWhere::CarryingAny(groups) => groups
            .iter()
            .any(|group| carries(&team.access_group_ids, group)),
        TeamWhere::CarryingAnyOrIdIn { groups, ids } => {
            ids.contains(&team.team_id)
                || groups
                    .iter()
                    .any(|group| carries(&team.access_group_ids, group))
        }
    }
}

pub(super) fn carries(groups: &Option<Vec<String>>, access_group_id: &str) -> bool {
    groups
        .as_deref()
        .unwrap_or_default()
        .iter()
        .any(|id| id.as_str() == access_group_id)
}

fn sorted_join(missing: Vec<&str>) -> String {
    let mut sorted = missing;
    sorted.sort_unstable();
    sorted.join(", ")
}
