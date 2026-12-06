use chrono::NaiveDateTime;

use crate::access_group_read::protocols::records::{
    AccessGroupRecord, AgentRecord, KeyRecord, TeamRecord,
};

pub const NEW_GROUP_ID: &str = "created-group";
pub const CREATED_AT: &str = "2024-01-01T00:00:00";
pub const UPDATED_AT: &str = "2024-01-02T00:00:00";
const TIMESTAMP_FORMAT: &str = "%Y-%m-%dT%H:%M:%S";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostCommitStep {
    CacheGroup,
    Invalidate,
    Registry,
    TeamsAdd,
    TeamsRemove,
    KeysAdd,
    KeysRemove,
}

#[derive(Clone, Default)]
pub struct FakeScript {
    pub fail_create_with: Option<String>,
    pub fail_update_with: Option<String>,
    pub fail_post_commit: Option<PostCommitStep>,
}

#[derive(Clone, Default)]
pub struct FakeState {
    pub groups: Vec<AccessGroupRecord>,
    pub teams: Vec<TeamRecord>,
    pub keys: Vec<KeyRecord>,
    pub agents: Vec<AgentRecord>,
}

#[must_use]
pub fn pinned(text: &str) -> NaiveDateTime {
    match NaiveDateTime::parse_from_str(text, TIMESTAMP_FORMAT) {
        Ok(timestamp) => timestamp,
        Err(_) => NaiveDateTime::MIN,
    }
}

#[must_use]
pub fn seeded_group(access_group_id: &str, access_group_name: &str) -> AccessGroupRecord {
    AccessGroupRecord {
        access_group_id: access_group_id.to_owned(),
        access_group_name: access_group_name.to_owned(),
        description: None,
        access_model_names: Some(Vec::new()),
        access_mcp_server_ids: Some(Vec::new()),
        access_agent_ids: Some(Vec::new()),
        assigned_team_ids: Some(Vec::new()),
        assigned_key_ids: Some(Vec::new()),
        created_at: pinned(CREATED_AT),
        created_by: None,
        updated_at: pinned(CREATED_AT),
        updated_by: None,
    }
}

#[must_use]
pub fn seeded_team(team_id: &str, team_alias: Option<&str>, groups: &[&str]) -> TeamRecord {
    TeamRecord {
        team_id: team_id.to_owned(),
        team_alias: team_alias.map(str::to_owned),
        access_group_ids: Some(groups.iter().map(|group| (*group).to_owned()).collect()),
    }
}

#[must_use]
pub fn seeded_key(token: &str, groups: &[&str]) -> KeyRecord {
    KeyRecord {
        token: token.to_owned(),
        access_group_ids: Some(groups.iter().map(|group| (*group).to_owned()).collect()),
    }
}

#[must_use]
pub fn seeded_agent(agent_id: &str, groups: &[&str]) -> AgentRecord {
    AgentRecord {
        agent_id: agent_id.to_owned(),
        access_group_ids: Some(groups.iter().map(|group| (*group).to_owned()).collect()),
    }
}
