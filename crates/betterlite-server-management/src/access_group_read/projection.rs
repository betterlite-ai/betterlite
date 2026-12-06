use std::collections::{BTreeMap, BTreeSet};

use super::error::AccessGroupReadError;
use super::protocols::records::{AccessGroupRecord, TeamRecord};
use super::types::{AccessGroupResource, AccessGroupResponse};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceNames {
    pub mcp_servers: BTreeMap<String, String>,
    pub agents: BTreeMap<String, String>,
    pub teams: BTreeMap<String, Option<String>>,
    pub keys: BTreeMap<String, String>,
}

// dict.fromkeys over every record's picked column: first-seen order, nulls skipped
#[must_use]
pub fn ids_across<Pick>(records: &[AccessGroupRecord], pick: Pick) -> Vec<String>
where
    Pick: Fn(&AccessGroupRecord) -> Option<&[String]>,
{
    let mut seen = BTreeSet::new();
    let mut ids = Vec::new();
    for record in records {
        for id in pick(record).unwrap_or_default() {
            if seen.insert(id.clone()) {
                ids.push(id.clone());
            }
        }
    }
    ids
}

// Every id keeps its place and its duplicates; only the label comes from the map, null when absent
#[must_use]
pub fn label<Lookup>(ids: &[String], name_of: Lookup) -> Vec<AccessGroupResource>
where
    Lookup: Fn(&str) -> Option<String>,
{
    ids.iter()
        .map(|id| AccessGroupResource {
            id: id.clone(),
            name: name_of(id.as_str()),
        })
        .collect()
}

#[must_use]
pub fn record_to_response(
    record: &AccessGroupRecord,
    assigned_team_ids: &[String],
    names: &ResourceNames,
) -> Result<AccessGroupResponse, AccessGroupReadError> {
    let Some(access_model_names) = record.access_model_names.clone() else {
        return Err(AccessGroupReadError::InvalidStoredRow {
            field: "access_model_names",
        });
    };
    let Some(access_mcp_server_ids) = record.access_mcp_server_ids.clone() else {
        return Err(AccessGroupReadError::InvalidStoredRow {
            field: "access_mcp_server_ids",
        });
    };
    let Some(access_agent_ids) = record.access_agent_ids.clone() else {
        return Err(AccessGroupReadError::InvalidStoredRow {
            field: "access_agent_ids",
        });
    };
    let Some(assigned_key_ids) = record.assigned_key_ids.clone() else {
        return Err(AccessGroupReadError::InvalidStoredRow {
            field: "assigned_key_ids",
        });
    };
    let access_mcp_servers = label(&access_mcp_server_ids, |id| {
        names.mcp_servers.get(id).cloned()
    });
    let access_agents = label(&access_agent_ids, |id| names.agents.get(id).cloned());
    let assigned_teams = label(assigned_team_ids, |id| {
        names.teams.get(id).cloned().flatten()
    });
    let assigned_keys = label(&assigned_key_ids, |id| names.keys.get(id).cloned());
    Ok(AccessGroupResponse {
        access_group_id: record.access_group_id.clone(),
        access_group_name: record.access_group_name.clone(),
        description: record.description.clone(),
        access_model_names,
        access_mcp_server_ids,
        access_agent_ids,
        assigned_team_ids: assigned_team_ids.to_vec(),
        assigned_key_ids,
        access_mcp_servers,
        access_agents,
        assigned_teams,
        assigned_keys,
        created_at: record.created_at,
        created_by: record.created_by.clone(),
        updated_at: record.updated_at,
        updated_by: record.updated_by.clone(),
    })
}

// The stored column minus ghost ids, then every team whose mirror lists the group, first seen wins
#[must_use]
pub fn attached_team_ids_by_group(
    records: &[AccessGroupRecord],
    teams: &[TeamRecord],
) -> BTreeMap<String, Vec<String>> {
    let real_team_ids: BTreeSet<&str> = teams.iter().map(|team| team.team_id.as_str()).collect();
    let mut attached = BTreeMap::new();
    for record in records {
        let mut seen = BTreeSet::new();
        let mut team_ids = Vec::new();
        for team_id in record.assigned_team_ids.as_deref().unwrap_or_default() {
            if real_team_ids.contains(team_id.as_str()) && seen.insert(team_id.clone()) {
                team_ids.push(team_id.clone());
            }
        }
        for team in teams {
            let carrying = team
                .access_group_ids
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|group_id| group_id == &record.access_group_id);
            if carrying && seen.insert(team.team_id.clone()) {
                team_ids.push(team.team_id.clone());
            }
        }
        attached.insert(record.access_group_id.clone(), team_ids);
    }
    attached
}
