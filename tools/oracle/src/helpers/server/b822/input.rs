use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
pub(crate) struct Input {
    pub(super) calls: Vec<Call>,
}

#[derive(Deserialize)]
pub(super) struct Call {
    pub(super) route: Route,
    #[serde(default)]
    pub(super) access_group_id: Option<String>,
    #[serde(default)]
    pub(super) alias: bool,
    #[serde(default)]
    pub(super) body: Option<Value>,
    pub(super) caller: Caller,
    #[serde(default)]
    pub(super) database: Option<Database>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Route {
    Create,
    Update,
    Delete,
}

#[derive(Deserialize)]
pub(super) struct Caller {
    pub(super) user_id: String,
    pub(super) user_role: String,
}

#[derive(Deserialize)]
pub(super) struct Database {
    #[serde(default)]
    pub(super) groups: Vec<GroupRow>,
    #[serde(default)]
    pub(super) teams: Vec<TeamRow>,
    #[serde(default)]
    pub(super) keys: Vec<KeyRow>,
    #[serde(default)]
    pub(super) agents: Vec<AgentRow>,
    #[serde(default)]
    pub(super) mcp_servers: Vec<McpRow>,
}

#[derive(Deserialize)]
pub(super) struct GroupRow {
    pub(super) access_group_id: String,
    pub(super) access_group_name: String,
    pub(super) access_model_names: Vec<String>,
    pub(super) access_mcp_server_ids: Vec<String>,
    pub(super) access_agent_ids: Vec<String>,
    pub(super) assigned_team_ids: Vec<String>,
    pub(super) assigned_key_ids: Vec<String>,
    pub(super) created_at: String,
    #[serde(default)]
    pub(super) description: Option<String>,
    #[serde(default)]
    pub(super) created_by: Option<String>,
    #[serde(default)]
    pub(super) updated_at: Option<String>,
    #[serde(default)]
    pub(super) updated_by: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct TeamRow {
    pub(super) team_id: String,
    #[serde(default)]
    pub(super) team_alias: Option<String>,
    #[serde(default)]
    pub(super) access_group_ids: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct KeyRow {
    pub(super) token: String,
    #[serde(default)]
    pub(super) key_alias: Option<String>,
    #[serde(default)]
    pub(super) access_group_ids: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct AgentRow {
    pub(super) agent_id: String,
    pub(super) agent_name: String,
    #[serde(default)]
    pub(super) access_group_ids: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct McpRow {
    pub(super) server_id: String,
    #[serde(default)]
    pub(super) alias: Option<String>,
    #[serde(default)]
    pub(super) server_name: Option<String>,
}
