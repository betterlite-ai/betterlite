use std::collections::BTreeSet;
use std::slice::from_ref;

use crate::access_group_read::projection::attached_team_ids_by_group;
use crate::access_group_read::protocols::records::{AccessGroupRecord, NewAccessGroup};
use crate::access_group_read::protocols::tables::TeamWhere;
use crate::access_group_read::types::{AccessGroupCreateRequest, AccessGroupUpdateRequest};

use super::changes::changes_for;
use super::effects::{MemberTarget, MembershipDirection};
use super::error::{AccessGroupWriteError, map_unique_conflict};
use super::session::{MemberRow, WriteSession, without_group};

#[derive(Debug)]
pub struct UpdateOutcome {
    pub record: AccessGroupRecord,
    pub teams_to_add: Vec<String>,
    pub teams_to_remove: Vec<String>,
    pub keys_to_add: Vec<String>,
    pub keys_to_remove: Vec<String>,
}

pub struct DeleteOutcome {
    pub detached_agent_ids: Vec<String>,
    pub affected_team_ids: Vec<String>,
    pub affected_key_tokens: Vec<String>,
}

// LiteLLM's create: name lookup, team check, row, then the team links and the key links
pub async fn create<Session>(
    session: &Session,
    request: &AccessGroupCreateRequest,
    actor: Option<String>,
) -> Result<AccessGroupRecord, AccessGroupWriteError>
where
    Session: WriteSession + ?Sized,
{
    ensure_name_free(session, &request.access_group_name).await?;
    let assigned_team_ids = request.assigned_team_ids.clone().unwrap_or_default();
    session.require_teams_exist(&assigned_team_ids).await?;
    let assigned_key_ids = request.assigned_key_ids.clone().unwrap_or_default();
    let new = NewAccessGroup {
        access_group_name: request.access_group_name.clone(),
        description: request.description.clone(),
        access_model_names: request.access_model_names.clone().unwrap_or_default(),
        access_mcp_server_ids: request.access_mcp_server_ids.clone().unwrap_or_default(),
        access_agent_ids: request.access_agent_ids.clone().unwrap_or_default(),
        assigned_team_ids: assigned_team_ids.clone(),
        assigned_key_ids: assigned_key_ids.clone(),
        created_by: actor.clone(),
        updated_by: actor,
    };
    let record = session
        .create_group(&new)
        .await
        .map_err(|error| map_unique_conflict(error, &request.access_group_name))?;
    for (target, ids) in [
        (MemberTarget::Team, &assigned_team_ids),
        (MemberTarget::Key, &assigned_key_ids),
    ] {
        session
            .change_membership(
                target,
                MembershipDirection::Add,
                &record.access_group_id,
                ids,
            )
            .await?;
    }
    Ok(record)
}

async fn ensure_name_free<Session>(
    session: &Session,
    access_group_name: &str,
) -> Result<(), AccessGroupWriteError>
where
    Session: WriteSession + ?Sized,
{
    if session.find_by_name(access_group_name).await?.is_some() {
        return Err(AccessGroupWriteError::DuplicateName {
            access_group_name: access_group_name.to_owned(),
        });
    }
    Ok(())
}

// LiteLLM's update: repaired old teams, stored old keys, supplied-or-old new sets, four deltas, then the writes
pub async fn update<Session>(
    session: &Session,
    access_group_id: &str,
    request: &AccessGroupUpdateRequest,
    actor: Option<String>,
) -> Result<UpdateOutcome, AccessGroupWriteError>
where
    Session: WriteSession + ?Sized,
{
    let Some(existing) = session.find_by_id(access_group_id).await? else {
        return Err(AccessGroupWriteError::NotFound {
            access_group_id: access_group_id.to_owned(),
        });
    };
    let supplied_team_ids = request.assigned_team_ids.clone().unwrap_or_default();
    session.require_teams_exist(&supplied_team_ids).await?;
    let (old_team_ids, old_key_ids) = stored_sets(session, access_group_id, &existing).await?;
    let (new_team_ids, new_key_ids) = supplied_sets(request, &old_team_ids, &old_key_ids);

    let changes = changes_for(request, actor)?;
    let name = request.access_group_name.clone().unwrap_or_default();
    let record = session
        .update_group(access_group_id, &changes)
        .await
        .map_err(|error| map_unique_conflict(error, &name))?;
    for (target, direction, ids) in
        membership_changes(&new_team_ids, &old_team_ids, &new_key_ids, &old_key_ids)
    {
        session
            .change_membership(target, direction, access_group_id, &ids)
            .await?;
    }

    Ok(UpdateOutcome {
        record,
        teams_to_add: new_team_ids.difference(&old_team_ids).cloned().collect(),
        teams_to_remove: old_team_ids.difference(&new_team_ids).cloned().collect(),
        keys_to_add: new_key_ids.difference(&old_key_ids).cloned().collect(),
        keys_to_remove: old_key_ids.difference(&new_key_ids).cloned().collect(),
    })
}

// LiteLLM repairs the teams that carry the group and trusts the stored key list
async fn stored_sets<Session>(
    session: &Session,
    access_group_id: &str,
    existing: &AccessGroupRecord,
) -> Result<(BTreeSet<String>, BTreeSet<String>), AccessGroupWriteError>
where
    Session: WriteSession + ?Sized,
{
    let stored_team_ids = existing.assigned_team_ids.clone().unwrap_or_default();
    let teams = session
        .find_teams(&TeamWhere::CarryingAnyOrIdIn {
            groups: vec![access_group_id.to_owned()],
            ids: stored_team_ids,
        })
        .await?;
    let attached = attached_team_ids_by_group(from_ref(existing), &teams);
    let team_ids = attached
        .get(access_group_id)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let key_ids = existing
        .assigned_key_ids
        .clone()
        .unwrap_or_default()
        .into_iter()
        .collect();
    Ok((team_ids, key_ids))
}

fn supplied_sets(
    request: &AccessGroupUpdateRequest,
    old_team_ids: &BTreeSet<String>,
    old_key_ids: &BTreeSet<String>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let team_ids = if request.fields_set.contains("assigned_team_ids") {
        request
            .assigned_team_ids
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect()
    } else {
        old_team_ids.clone()
    };
    let key_ids = if request.fields_set.contains("assigned_key_ids") {
        request
            .assigned_key_ids
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect()
    } else {
        old_key_ids.clone()
    };
    (team_ids, key_ids)
}

fn membership_changes(
    new_team_ids: &BTreeSet<String>,
    old_team_ids: &BTreeSet<String>,
    new_key_ids: &BTreeSet<String>,
    old_key_ids: &BTreeSet<String>,
) -> Vec<(MemberTarget, MembershipDirection, Vec<String>)> {
    let mut changes = Vec::with_capacity(4);
    for (target, new_ids, old_ids) in [
        (MemberTarget::Team, new_team_ids, old_team_ids),
        (MemberTarget::Key, new_key_ids, old_key_ids),
    ] {
        let added = new_ids.difference(old_ids).cloned().collect();
        let removed = old_ids.difference(new_ids).cloned().collect();
        changes.push((target, MembershipDirection::Add, added));
        changes.push((target, MembershipDirection::Remove, removed));
    }
    changes
}

// LiteLLM's delete: mirrored rows lose the group directly, stored-only ids go through B2340, then agents and the row
pub async fn delete<Session>(
    session: &Session,
    access_group_id: &str,
) -> Result<DeleteOutcome, AccessGroupWriteError>
where
    Session: WriteSession + ?Sized,
{
    let Some(existing) = session.find_by_id(access_group_id).await? else {
        return Err(AccessGroupWriteError::NotFound {
            access_group_id: access_group_id.to_owned(),
        });
    };
    let teams = session
        .find_teams(&TeamWhere::CarryingAny(vec![access_group_id.to_owned()]))
        .await?;
    let stored_team_ids = existing.assigned_team_ids.clone().unwrap_or_default();
    let affected_team_ids =
        detach_members(session, access_group_id, &teams, &stored_team_ids).await?;

    let keys = session.find_keys_carrying(access_group_id).await?;
    let stored_key_ids = existing.assigned_key_ids.clone().unwrap_or_default();
    let affected_key_tokens =
        detach_members(session, access_group_id, &keys, &stored_key_ids).await?;

    let detached_agent_ids = session.detach_agents(access_group_id).await?;
    session.delete_group(access_group_id).await?;

    Ok(DeleteOutcome {
        detached_agent_ids,
        affected_team_ids,
        affected_key_tokens,
    })
}

async fn detach_members<Session, Row>(
    session: &Session,
    access_group_id: &str,
    rows: &[Row],
    stored_ids: &[String],
) -> Result<Vec<String>, AccessGroupWriteError>
where
    Session: WriteSession + ?Sized,
    Row: MemberRow + Sync,
{
    let mut present: BTreeSet<String> = BTreeSet::new();
    for row in rows {
        let remaining = without_group(row.groups(), access_group_id);
        session
            .set_owner_groups(Row::TARGET, row.owner(), &remaining)
            .await?;
        present.insert(row.owner().to_owned());
    }
    let out_of_sync: Vec<String> = stored_ids
        .iter()
        .filter(|owner| !present.contains(*owner))
        .cloned()
        .collect();
    session
        .change_membership(
            Row::TARGET,
            MembershipDirection::Remove,
            access_group_id,
            &out_of_sync,
        )
        .await?;
    let mut touching = present;
    touching.extend(stored_ids.iter().cloned());
    Ok(touching.into_iter().collect())
}
