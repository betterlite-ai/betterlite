use std::future::{Future, ready};
use std::sync::{Mutex, MutexGuard};

use crate::access_group_read::protocols::error::AccessGroupStoreError;
use crate::access_group_read::protocols::records::{
    AccessGroupChanges, AccessGroupRecord, FieldWrite, KeyRecord, NewAccessGroup, TeamRecord,
};
use crate::access_group_read::protocols::tables::TeamWhere;

use crate::access_group_write::effects::{MemberTarget, MembershipDirection};
use crate::access_group_write::error::AccessGroupWriteError;
use crate::access_group_write::session::{WriteSession, without_group};

use super::session_reads::{
    GroupKey, apply_memberships, assign, carries, group_where, keys_carrying, teams_matching,
    unknown_teams,
};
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
        let key = GroupKey::Id(access_group_id);
        ready(Ok(group_where(&lock_state(self.state), key)))
    }

    fn find_by_name(
        &self,
        access_group_name: &str,
    ) -> impl Future<Output = Result<Option<AccessGroupRecord>, AccessGroupWriteError>> + Send {
        let key = GroupKey::Name(access_group_name);
        ready(Ok(group_where(&lock_state(self.state), key)))
    }

    fn require_teams_exist(
        &self,
        team_ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        let missing = unknown_teams(&lock_state(self.state), team_ids);
        ready(missing.map_or(Ok(()), |unknown| {
            Err(AccessGroupWriteError::UnknownTeams { team_ids: unknown })
        }))
    }

    fn find_teams(
        &self,
        filter: &TeamWhere,
    ) -> impl Future<Output = Result<Vec<TeamRecord>, AccessGroupWriteError>> + Send {
        ready(Ok(teams_matching(&lock_state(self.state), filter)))
    }

    fn find_keys_carrying(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<Vec<KeyRecord>, AccessGroupWriteError>> + Send {
        ready(Ok(keys_carrying(&lock_state(self.state), access_group_id)))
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
        apply_changes(&mut record, changes);
        if let Some(slot) = state.groups.get_mut(index) {
            *slot = record.clone();
        }
        drop(state);
        ready(Ok(record))
    }

    fn delete_group(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        let mut state = lock_state(self.state);
        let remaining = state.groups.len();
        state
            .groups
            .retain(|group| group.access_group_id != access_group_id);
        let deleted = remaining != state.groups.len();
        drop(state);
        if deleted {
            ready(Ok(()))
        } else {
            ready(Err(AccessGroupWriteError::from(
                AccessGroupStoreError::RecordNotFound,
            )))
        }
    }

    fn set_owner_groups(
        &self,
        target: MemberTarget,
        owner: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        let mut state = lock_state(self.state);
        let assigned = match target {
            MemberTarget::Team => assign(&mut state.teams, owner, ids),
            MemberTarget::Key => assign(&mut state.keys, owner, ids),
        };
        drop(state);
        ready(assigned)
    }

    fn change_membership(
        &self,
        target: MemberTarget,
        direction: MembershipDirection,
        access_group_id: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        let mut state = lock_state(self.state);
        match target {
            MemberTarget::Team => {
                apply_memberships(&mut state.teams, ids, access_group_id, direction);
            }
            MemberTarget::Key => {
                apply_memberships(&mut state.keys, ids, access_group_id, direction);
            }
        }
        drop(state);
        ready(Ok(()))
    }

    fn detach_agents(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<Vec<String>, AccessGroupWriteError>> + Send {
        let mut state = lock_state(self.state);
        let mut detached = Vec::new();
        for agent in &mut state.agents {
            if !carries(agent.access_group_ids.as_deref(), access_group_id) {
                continue;
            }
            detached.push(agent.agent_id.clone());
            agent.access_group_ids = Some(without_group(
                agent.access_group_ids.as_deref(),
                access_group_id,
            ));
        }
        drop(state);
        ready(Ok(detached))
    }
}

// The columns a PUT moves before the row is stored, in LiteLLM's exclude_unset order
fn apply_changes(record: &mut AccessGroupRecord, changes: &AccessGroupChanges) {
    if let Some(name) = &changes.access_group_name {
        record.access_group_name.clone_from(name);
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
    record.updated_by.clone_from(&changes.updated_by);
    record.updated_at = pinned(UPDATED_AT);
}
