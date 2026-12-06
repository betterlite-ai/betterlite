use std::future::{Future, ready};
use std::sync::{Mutex, MutexGuard};

use crate::access_group_read::protocols::error::AccessGroupStoreError;
use crate::access_group_read::protocols::records::{
    AccessGroupChanges, AccessGroupRecord, FieldWrite, KeyRecord, NewAccessGroup, TeamRecord,
};
use crate::access_group_read::protocols::tables::TeamWhere;

use crate::access_group_write::error::AccessGroupWriteError;
use crate::access_group_write::session::WriteSession;

use super::state::{CREATED_AT, FakeScript, FakeState, NEW_GROUP_ID, UPDATED_AT, pinned};

pub(super) fn lock_state(state: &Mutex<FakeState>) -> MutexGuard<'_, FakeState> {
    match state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

pub struct FakeSession<'state> {
    pub state: &'state Mutex<FakeState>,
    pub script: &'state FakeScript,
}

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

    fn create_group(
        &self,
        new: &NewAccessGroup,
    ) -> impl Future<Output = Result<AccessGroupRecord, AccessGroupWriteError>> + Send {
        if let Some(message) = &self.script.fail_create_with {
            return ready(Err(AccessGroupWriteError::internal(message.clone())));
        }
        let record = AccessGroupRecord {
            access_group_id: NEW_GROUP_ID.to_owned(),
            access_group_name: new.access_group_name.clone(),
            description: new.description.clone(),
            access_model_names: Some(new.access_model_names.clone()),
            access_mcp_server_ids: Some(new.access_mcp_server_ids.clone()),
            access_agent_ids: Some(new.access_agent_ids.clone()),
            assigned_team_ids: Some(new.assigned_team_ids.clone()),
            assigned_key_ids: Some(new.assigned_key_ids.clone()),
            created_at: pinned(CREATED_AT),
            created_by: new.created_by.clone(),
            updated_at: pinned(CREATED_AT),
            updated_by: new.updated_by.clone(),
        };
        lock_state(self.state).groups.push(record.clone());
        ready(Ok(record))
    }

    fn update_group(
        &self,
        access_group_id: &str,
        changes: &AccessGroupChanges,
    ) -> impl Future<Output = Result<AccessGroupRecord, AccessGroupWriteError>> + Send {
        if let Some(message) = &self.script.fail_update_with {
            return ready(Err(AccessGroupWriteError::internal(message.clone())));
        }
        let mut state = lock_state(self.state);
        let Some(index) = state
            .groups
            .iter()
            .position(|group| group.access_group_id == access_group_id)
        else {
            return ready(Err(AccessGroupWriteError::from(
                AccessGroupStoreError::RecordNotFound,
            )));
        };
        let Some(existing) = state.groups.get(index) else {
            return ready(Err(AccessGroupWriteError::from(
                AccessGroupStoreError::RecordNotFound,
            )));
        };
        let mut record = existing.clone();
        if let Some(name) = &changes.access_group_name {
            record.access_group_name = name.clone();
        }
        match &changes.description {
            FieldWrite::Unchanged => {}
            FieldWrite::Null => record.description = None,
            FieldWrite::Set(text) => record.description = Some(text.clone()),
        }
        if let Some(list) = &changes.access_model_names {
            record.access_model_names = Some(list.clone());
        }
        if let Some(list) = &changes.access_mcp_server_ids {
            record.access_mcp_server_ids = Some(list.clone());
        }
        if let Some(list) = &changes.access_agent_ids {
            record.access_agent_ids = Some(list.clone());
        }
        if let Some(list) = &changes.assigned_team_ids {
            record.assigned_team_ids = Some(list.clone());
        }
        if let Some(list) = &changes.assigned_key_ids {
            record.assigned_key_ids = Some(list.clone());
        }
        record.updated_by = changes.updated_by.clone();
        record.updated_at = pinned(UPDATED_AT);
        if let Some(slot) = state.groups.get_mut(index) {
            *slot = record.clone();
        }
        ready(Ok(record))
    }

    fn delete_group(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        let mut state = lock_state(self.state);
        let Some(index) = state
            .groups
            .iter()
            .position(|group| group.access_group_id == access_group_id)
        else {
            return ready(Err(AccessGroupWriteError::from(
                AccessGroupStoreError::RecordNotFound,
            )));
        };
        state.groups.remove(index);
        ready(Ok(()))
    }

    fn set_team_groups(
        &self,
        team_id: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        let mut state = lock_state(self.state);
        let Some(team) = state.teams.iter_mut().find(|team| team.team_id == team_id) else {
            return ready(Err(AccessGroupWriteError::from(
                AccessGroupStoreError::RecordNotFound,
            )));
        };
        team.access_group_ids = Some(ids.to_vec());
        ready(Ok(()))
    }

    fn set_key_groups(
        &self,
        token: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        let mut state = lock_state(self.state);
        let Some(key) = state.keys.iter_mut().find(|key| key.token == token) else {
            return ready(Err(AccessGroupWriteError::from(
                AccessGroupStoreError::RecordNotFound,
            )));
        };
        key.access_group_ids = Some(ids.to_vec());
        ready(Ok(()))
    }

    fn add_teams(
        &self,
        access_group_id: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        let mut state = lock_state(self.state);
        for team_id in ids {
            let Some(team) = state.teams.iter_mut().find(|team| &team.team_id == team_id) else {
                continue;
            };
            if let Some(groups) = groups_with_added(team.access_group_ids.clone(), access_group_id)
            {
                team.access_group_ids = Some(groups);
            }
        }
        ready(Ok(()))
    }

    fn remove_teams(
        &self,
        access_group_id: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        let mut state = lock_state(self.state);
        for team_id in ids {
            let Some(team) = state.teams.iter_mut().find(|team| &team.team_id == team_id) else {
                continue;
            };
            if let Some(groups) =
                groups_with_removed(team.access_group_ids.clone(), access_group_id)
            {
                team.access_group_ids = Some(groups);
            }
        }
        ready(Ok(()))
    }

    fn add_keys(
        &self,
        access_group_id: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        let mut state = lock_state(self.state);
        for token in ids {
            let Some(key) = state.keys.iter_mut().find(|key| &key.token == token) else {
                continue;
            };
            if let Some(groups) = groups_with_added(key.access_group_ids.clone(), access_group_id) {
                key.access_group_ids = Some(groups);
            }
        }
        ready(Ok(()))
    }

    fn remove_keys(
        &self,
        access_group_id: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        let mut state = lock_state(self.state);
        for token in ids {
            let Some(key) = state.keys.iter_mut().find(|key| &key.token == token) else {
                continue;
            };
            if let Some(groups) = groups_with_removed(key.access_group_ids.clone(), access_group_id)
            {
                key.access_group_ids = Some(groups);
            }
        }
        ready(Ok(()))
    }

    fn detach_agents(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<Vec<String>, AccessGroupWriteError>> + Send {
        let mut state = lock_state(self.state);
        let carrying: Vec<String> = state
            .agents
            .iter()
            .filter(|agent| carries(&agent.access_group_ids, access_group_id))
            .map(|agent| agent.agent_id.clone())
            .collect();
        for agent_id in &carrying {
            let Some(agent) = state
                .agents
                .iter_mut()
                .find(|agent| &agent.agent_id == agent_id)
            else {
                continue;
            };
            agent.access_group_ids = Some(without_group(
                agent.access_group_ids.as_deref(),
                access_group_id,
            ));
        }
        ready(Ok(carrying))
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

fn carries(groups: &Option<Vec<String>>, access_group_id: &str) -> bool {
    groups
        .as_deref()
        .unwrap_or_default()
        .iter()
        .any(|id| id.as_str() == access_group_id)
}

fn without_group(groups: Option<&[String]>, access_group_id: &str) -> Vec<String> {
    groups
        .unwrap_or_default()
        .iter()
        .filter(|id| id.as_str() != access_group_id)
        .cloned()
        .collect()
}

fn groups_with_added(existing: Option<Vec<String>>, access_group_id: &str) -> Option<Vec<String>> {
    let mut groups = existing.unwrap_or_default();
    if groups.iter().any(|id| id.as_str() == access_group_id) {
        return None;
    }
    groups.push(access_group_id.to_owned());
    Some(groups)
}

fn groups_with_removed(
    existing: Option<Vec<String>>,
    access_group_id: &str,
) -> Option<Vec<String>> {
    let groups = existing?;
    if !groups.iter().any(|id| id.as_str() == access_group_id) {
        return None;
    }
    Some(without_group(Some(&groups), access_group_id))
}

fn sorted_join(missing: Vec<&str>) -> String {
    let mut sorted = missing;
    sorted.sort_unstable();
    sorted.join(", ")
}
