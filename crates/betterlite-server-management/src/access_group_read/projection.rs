use std::collections::{BTreeMap, BTreeSet};

use super::error::{AccessGroupReadError, required_list};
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

// The four list columns a response requires; assigned_team_ids comes from the team mirror instead
pub(super) struct ResponseLists {
    pub(super) access_model_names: Vec<String>,
    pub(super) access_mcp_server_ids: Vec<String>,
    pub(super) access_agent_ids: Vec<String>,
    pub(super) assigned_key_ids: Vec<String>,
}

pub(super) fn response_lists(
    record: &AccessGroupRecord,
) -> Result<ResponseLists, AccessGroupReadError> {
    Ok(ResponseLists {
        access_model_names: required_list(
            record.access_model_names.as_deref(),
            "access_model_names",
        )?,
        access_mcp_server_ids: required_list(
            record.access_mcp_server_ids.as_deref(),
            "access_mcp_server_ids",
        )?,
        access_agent_ids: required_list(record.access_agent_ids.as_deref(), "access_agent_ids")?,
        assigned_key_ids: required_list(record.assigned_key_ids.as_deref(), "assigned_key_ids")?,
    })
}

fn response_labels(
    lists: &ResponseLists,
    assigned_team_ids: &[String],
    names: &ResourceNames,
) -> [Vec<AccessGroupResource>; 4] {
    [
        label(&lists.access_mcp_server_ids, |id| {
            names.mcp_servers.get(id).cloned()
        }),
        label(&lists.access_agent_ids, |id| names.agents.get(id).cloned()),
        label(assigned_team_ids, |id| {
            names.teams.get(id).cloned().flatten()
        }),
        label(&lists.assigned_key_ids, |id| names.keys.get(id).cloned()),
    ]
}

pub fn record_to_response(
    record: &AccessGroupRecord,
    assigned_team_ids: &[String],
    names: &ResourceNames,
) -> Result<AccessGroupResponse, AccessGroupReadError> {
    let lists = response_lists(record)?;
    let [
        access_mcp_servers,
        access_agents,
        assigned_teams,
        assigned_keys,
    ] = response_labels(&lists, assigned_team_ids, names);
    Ok(AccessGroupResponse {
        access_group_id: record.access_group_id.clone(),
        access_group_name: record.access_group_name.clone(),
        description: record.description.clone(),
        access_model_names: lists.access_model_names,
        access_mcp_server_ids: lists.access_mcp_server_ids,
        access_agent_ids: lists.access_agent_ids,
        assigned_team_ids: assigned_team_ids.to_vec(),
        assigned_key_ids: lists.assigned_key_ids,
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
