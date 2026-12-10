use std::collections::BTreeSet;
use std::fmt::Display;

use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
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

pub(super) fn failure<Message>(class: &str, message: Message) -> Box<HelperError>
where
    Message: Display,
{
    Box::new(HelperError {
        class: class.to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: message.to_string(),
    })
}
