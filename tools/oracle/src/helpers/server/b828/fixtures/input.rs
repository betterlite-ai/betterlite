use betterlite_server_management::organization_members::fixtures::seed::MemberSeed;
use serde::Deserialize;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Endpoint {
    Add,
    Update,
    Delete,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Caller {
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub user_role: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub endpoint: Endpoint,
    pub database: bool,
    pub caller: Caller,
    pub seed: MemberSeed,
    pub request: serde_json::Value,
}
