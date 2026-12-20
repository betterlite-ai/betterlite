use chrono::NaiveDateTime;
use serde::Serialize;

use crate::access_group_read::protocols::records::{
    AccessGroupRecord, AgentRecord, KeyRecord, TeamRecord,
};

use super::state::FakeState;

#[derive(Serialize)]
pub struct GroupView {
    pub access_group_id: String,
    pub access_group_name: String,
    pub description: Option<String>,
    pub access_model_names: Option<Vec<String>>,
    pub access_mcp_server_ids: Option<Vec<String>>,
    pub access_agent_ids: Option<Vec<String>>,
    pub assigned_team_ids: Option<Vec<String>>,
    pub assigned_key_ids: Option<Vec<String>>,
    pub created_at: NaiveDateTime,
    pub created_by: Option<String>,
    pub updated_at: NaiveDateTime,
    pub updated_by: Option<String>,
}

#[derive(Serialize)]
pub struct TeamView {
    pub team_id: String,
    pub team_alias: Option<String>,
    pub access_group_ids: Option<Vec<String>>,
}

#[derive(Serialize)]
pub struct KeyView {
    pub token: String,
    pub access_group_ids: Option<Vec<String>>,
}

#[derive(Serialize)]
pub struct AgentView {
    pub agent_id: String,
    pub access_group_ids: Option<Vec<String>>,
}

// The tables after one call, ordered by their ids so both fakes serialize the same JSON
#[derive(Default, Serialize)]
pub struct FakeSnapshot {
    pub groups: Vec<GroupView>,
    pub teams: Vec<TeamView>,
    pub keys: Vec<KeyView>,
    pub agents: Vec<AgentView>,
}

impl FakeSnapshot {
    #[must_use]
    pub fn capture(state: &FakeState) -> Self {
        let mut groups: Vec<GroupView> = state.groups.iter().map(GroupView::from).collect();
        groups.sort_by(|left, right| left.access_group_id.cmp(&right.access_group_id));
        let mut teams: Vec<TeamView> = state.teams.iter().map(TeamView::from).collect();
        teams.sort_by(|left, right| left.team_id.cmp(&right.team_id));
        let mut keys: Vec<KeyView> = state.keys.iter().map(KeyView::from).collect();
        keys.sort_by(|left, right| left.token.cmp(&right.token));
        let mut agents: Vec<AgentView> = state.agents.iter().map(AgentView::from).collect();
        agents.sort_by(|left, right| left.agent_id.cmp(&right.agent_id));
        Self {
            groups,
            teams,
            keys,
            agents,
        }
    }
}

impl From<&AccessGroupRecord> for GroupView {
    fn from(record: &AccessGroupRecord) -> Self {
        Self {
            access_group_id: record.access_group_id.clone(),
            access_group_name: record.access_group_name.clone(),
            description: record.description.clone(),
            access_model_names: record.access_model_names.clone(),
            access_mcp_server_ids: record.access_mcp_server_ids.clone(),
            access_agent_ids: record.access_agent_ids.clone(),
            assigned_team_ids: record.assigned_team_ids.clone(),
            assigned_key_ids: record.assigned_key_ids.clone(),
            created_at: record.created_at,
            created_by: record.created_by.clone(),
            updated_at: record.updated_at,
            updated_by: record.updated_by.clone(),
        }
    }
}

impl From<&TeamRecord> for TeamView {
    fn from(record: &TeamRecord) -> Self {
        Self {
            team_id: record.team_id.clone(),
            team_alias: record.team_alias.clone(),
            access_group_ids: record.access_group_ids.clone(),
        }
    }
}

impl From<&KeyRecord> for KeyView {
    fn from(record: &KeyRecord) -> Self {
        Self {
            token: record.token.clone(),
            access_group_ids: record.access_group_ids.clone(),
        }
    }
}

impl From<&AgentRecord> for AgentView {
    fn from(record: &AgentRecord) -> Self {
        Self {
            agent_id: record.agent_id.clone(),
            access_group_ids: record.access_group_ids.clone(),
        }
    }
}
