use std::collections::BTreeSet;

use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use serde::Deserialize;

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Entry {
    Validate,
    WithPermission,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CallerInput {
    #[serde(default)]
    pub(super) user_id: Option<String>,
    #[serde(default)]
    pub(super) user_role: Option<UserRole>,
    #[serde(default)]
    pub(super) team_id: Option<String>,
}

// The collaborators the update policy reads, injected the way the proxy injects its globals.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    pub(super) entry: Entry,
    pub(super) request: JsonData,
    pub(super) existing: serde_json::Value,
    pub(super) caller: CallerInput,
    #[serde(default)]
    pub(super) settings: serde_json::Value,
    #[serde(default)]
    pub(super) teams: Vec<serde_json::Value>,
    #[serde(default)]
    pub(super) orgs: Vec<serde_json::Value>,
    pub(super) router: Option<bool>,
    pub(super) database: Option<bool>,
    #[serde(default)]
    pub(super) denies: BTreeSet<String>,
    pub(super) normalize_mcp: Option<Vec<String>>,
}
