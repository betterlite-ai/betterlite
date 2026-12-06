use std::collections::BTreeMap;
use std::slice::from_ref;

use super::database::AccessGroupReadDatabase;
use super::error::AccessGroupReadError;
use super::names::GroupDisplayNames;
use super::projection::{
    ResourceNames, attached_team_ids_by_group, ids_across, record_to_response,
};
use super::protocols::records::{AccessGroupRecord, TeamRecord};
use super::protocols::tables::TeamWhere;
use super::types::AccessGroupResponse;

// The one team query a projection makes: rows carrying any group, or listed on one
pub async fn teams_touching<Database>(
    database: &Database,
    records: &[AccessGroupRecord],
) -> Result<Vec<TeamRecord>, AccessGroupReadError>
where
    Database: AccessGroupReadDatabase + ?Sized,
{
    let groups = records
        .iter()
        .map(|record| record.access_group_id.clone())
        .collect();
    let ids = ids_across(records, |record| record.assigned_team_ids.as_deref());
    let teams = database
        .find_teams(&TeamWhere::CarryingAnyOrIdIn { groups, ids })
        .await?;
    Ok(teams)
}

pub async fn responses_for<Database, Names>(
    database: &Database,
    names: &Names,
    records: &[AccessGroupRecord],
) -> Result<Vec<AccessGroupResponse>, AccessGroupReadError>
where
    Database: AccessGroupReadDatabase + ?Sized,
    Names: GroupDisplayNames + ?Sized,
{
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let teams = teams_touching(database, records).await?;
    let mcp_ids = ids_across(records, |record| record.access_mcp_server_ids.as_deref());
    let agent_ids = ids_across(records, |record| record.access_agent_ids.as_deref());
    let key_ids = ids_across(records, |record| record.assigned_key_ids.as_deref());
    let (mcp_servers, agents, keys) = tokio::join!(
        names.mcp_server_names(&mcp_ids),
        names.agent_names(&agent_ids),
        names.key_names(&key_ids),
    );
    let resource_names = ResourceNames {
        mcp_servers: mcp_servers?,
        agents: agents?,
        teams: teams
            .iter()
            .map(|team| (team.team_id.clone(), team.team_alias.clone()))
            .collect::<BTreeMap<String, Option<String>>>(),
        keys: keys?,
    };
    let attached = attached_team_ids_by_group(records, &teams);
    let mut responses = Vec::with_capacity(records.len());
    for record in records {
        let assigned_team_ids = attached
            .get(&record.access_group_id)
            .cloned()
            .unwrap_or_default();
        responses.push(record_to_response(
            record,
            &assigned_team_ids,
            &resource_names,
        )?);
    }
    Ok(responses)
}

pub async fn response_for<Database, Names>(
    database: &Database,
    names: &Names,
    record: &AccessGroupRecord,
) -> Result<AccessGroupResponse, AccessGroupReadError>
where
    Database: AccessGroupReadDatabase + ?Sized,
    Names: GroupDisplayNames + ?Sized,
{
    let mut responses = responses_for(database, names, from_ref(record)).await?;
    responses.pop().ok_or(AccessGroupReadError::MissingResponse)
}

pub async fn attached_team_ids_for<Database>(
    database: &Database,
    records: &[AccessGroupRecord],
) -> Result<BTreeMap<String, Vec<String>>, AccessGroupReadError>
where
    Database: AccessGroupReadDatabase + ?Sized,
{
    if records.is_empty() {
        return Ok(BTreeMap::new());
    }
    let teams = teams_touching(database, records).await?;
    Ok(attached_team_ids_by_group(records, &teams))
}
