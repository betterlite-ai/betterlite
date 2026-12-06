use std::collections::BTreeSet;
use std::slice::from_ref;

use crate::access_group_read::projection::attached_team_ids_by_group;
use crate::access_group_read::protocols::records::{
    AccessGroupChanges, AccessGroupRecord, FieldWrite, NewAccessGroup,
};
use crate::access_group_read::protocols::tables::TeamWhere;
use crate::access_group_read::types::{AccessGroupCreateRequest, AccessGroupUpdateRequest};

use super::error::AccessGroupWriteError;
use super::session::WriteSession;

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
    if session
        .find_by_name(&request.access_group_name)
        .await?
        .is_some()
    {
        return Err(AccessGroupWriteError::DuplicateName {
            access_group_name: request.access_group_name.clone(),
        });
    }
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
    let record = session.create_group(&new).await?;
    session
        .add_teams(&record.access_group_id, &assigned_team_ids)
        .await?;
    session
        .add_keys(&record.access_group_id, &assigned_key_ids)
        .await?;
    Ok(record)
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

    let stored_team_ids = existing.assigned_team_ids.clone().unwrap_or_default();
    let teams = session
        .find_teams(&TeamWhere::CarryingAnyOrIdIn {
            groups: vec![access_group_id.to_owned()],
            ids: stored_team_ids,
        })
        .await?;
    let attached = attached_team_ids_by_group(from_ref(&existing), &teams);
    let old_team_ids: BTreeSet<String> = attached
        .get(access_group_id)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let old_key_ids: BTreeSet<String> = existing
        .assigned_key_ids
        .clone()
        .unwrap_or_default()
        .into_iter()
        .collect();

    let new_team_ids: BTreeSet<String> = if request.fields_set.contains("assigned_team_ids") {
        supplied_team_ids.into_iter().collect()
    } else {
        old_team_ids.clone()
    };
    let new_key_ids: BTreeSet<String> = if request.fields_set.contains("assigned_key_ids") {
        request
            .assigned_key_ids
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect()
    } else {
        old_key_ids.clone()
    };

    let teams_to_add: Vec<String> = new_team_ids.difference(&old_team_ids).cloned().collect();
    let teams_to_remove: Vec<String> = old_team_ids.difference(&new_team_ids).cloned().collect();
    let keys_to_add: Vec<String> = new_key_ids.difference(&old_key_ids).cloned().collect();
    let keys_to_remove: Vec<String> = old_key_ids.difference(&new_key_ids).cloned().collect();

    let changes = changes_for(request, actor)?;
    let record = session.update_group(access_group_id, &changes).await?;

    session.add_teams(access_group_id, &teams_to_add).await?;
    session
        .remove_teams(access_group_id, &teams_to_remove)
        .await?;
    session.add_keys(access_group_id, &keys_to_add).await?;
    session
        .remove_keys(access_group_id, &keys_to_remove)
        .await?;

    Ok(UpdateOutcome {
        record,
        teams_to_add,
        teams_to_remove,
        keys_to_add,
        keys_to_remove,
    })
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

    let teams_with_group = session
        .find_teams(&TeamWhere::CarryingAny(vec![access_group_id.to_owned()]))
        .await?;
    let stored_team_ids = existing.assigned_team_ids.clone().unwrap_or_default();
    let mut affected_team_ids: BTreeSet<String> = teams_with_group
        .iter()
        .map(|team| team.team_id.clone())
        .collect();
    affected_team_ids.extend(stored_team_ids.iter().cloned());

    let keys_with_group = session.find_keys_carrying(access_group_id).await?;
    let stored_key_ids = existing.assigned_key_ids.clone().unwrap_or_default();
    let mut affected_key_tokens: BTreeSet<String> = keys_with_group
        .iter()
        .map(|key| key.token.clone())
        .collect();
    affected_key_tokens.extend(stored_key_ids.iter().cloned());

    for team in &teams_with_group {
        let groups = without_group(team.access_group_ids.as_deref(), access_group_id);
        session.set_team_groups(&team.team_id, &groups).await?;
    }
    let out_of_sync_team_ids: Vec<String> = stored_team_ids
        .iter()
        .filter(|team_id| {
            !teams_with_group
                .iter()
                .any(|team| &team.team_id == *team_id)
        })
        .cloned()
        .collect();
    session
        .remove_teams(access_group_id, &out_of_sync_team_ids)
        .await?;

    for key in &keys_with_group {
        let groups = without_group(key.access_group_ids.as_deref(), access_group_id);
        session.set_key_groups(&key.token, &groups).await?;
    }
    let out_of_sync_key_tokens: Vec<String> = stored_key_ids
        .iter()
        .filter(|token| !keys_with_group.iter().any(|key| &key.token == *token))
        .cloned()
        .collect();
    session
        .remove_keys(access_group_id, &out_of_sync_key_tokens)
        .await?;

    let detached_agent_ids = session.detach_agents(access_group_id).await?;
    session.delete_group(access_group_id).await?;

    Ok(DeleteOutcome {
        detached_agent_ids,
        affected_team_ids: affected_team_ids.into_iter().collect(),
        affected_key_tokens: affected_key_tokens.into_iter().collect(),
    })
}

fn without_group(groups: Option<&[String]>, access_group_id: &str) -> Vec<String> {
    groups
        .unwrap_or_default()
        .iter()
        .filter(|id| id.as_str() != access_group_id)
        .cloned()
        .collect()
}

fn changes_for(
    request: &AccessGroupUpdateRequest,
    actor: Option<String>,
) -> Result<AccessGroupChanges, AccessGroupWriteError> {
    let access_group_name = if request.fields_set.contains("access_group_name") {
        let Some(name) = &request.access_group_name else {
            return Err(AccessGroupWriteError::internal(
                "access_group_name cannot be null",
            ));
        };
        Some(name.clone())
    } else {
        None
    };
    let description = if request.fields_set.contains("description") {
        match &request.description {
            Some(text) => FieldWrite::Set(text.clone()),
            None => FieldWrite::Null,
        }
    } else {
        FieldWrite::Unchanged
    };
    Ok(AccessGroupChanges {
        access_group_name,
        description,
        access_model_names: changed_list(
            &request.fields_set,
            "access_model_names",
            &request.access_model_names,
        ),
        access_mcp_server_ids: changed_list(
            &request.fields_set,
            "access_mcp_server_ids",
            &request.access_mcp_server_ids,
        ),
        access_agent_ids: changed_list(
            &request.fields_set,
            "access_agent_ids",
            &request.access_agent_ids,
        ),
        assigned_team_ids: changed_list(
            &request.fields_set,
            "assigned_team_ids",
            &request.assigned_team_ids,
        ),
        assigned_key_ids: changed_list(
            &request.fields_set,
            "assigned_key_ids",
            &request.assigned_key_ids,
        ),
        updated_by: actor,
    })
}

fn changed_list(
    fields_set: &BTreeSet<String>,
    field: &str,
    value: &Option<Vec<String>>,
) -> Option<Vec<String>> {
    if fields_set.contains(field) {
        return Some(value.clone().unwrap_or_default());
    }
    None
}
