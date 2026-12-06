use std::collections::BTreeMap;

use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_management::member_request_contracts::callbacks::CallbackType;
use serde::Deserialize;

#[derive(Deserialize)]
pub(crate) struct Input {
    pub(super) calls: Vec<Call>,
}

#[derive(Deserialize)]
pub(super) struct Call {
    pub(super) operation: Operation,
    pub(super) database: bool,
    pub(super) team_id: String,
    #[serde(default)]
    pub(super) team: Option<JsonData>,
    pub(super) caller: Caller,
    #[serde(default)]
    pub(super) litellm_changed_by: Option<String>,
    pub(super) callback: Callback,
    #[serde(default)]
    pub(super) refresh_fails: bool,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub(super) enum Operation {
    Add,
    Delete,
}

#[derive(Deserialize)]
pub(super) struct Caller {
    pub(super) user_id: String,
    #[serde(default)]
    pub(super) user_role: Option<UserRole>,
    #[serde(default)]
    pub(super) org_admin: bool,
}

#[derive(Deserialize)]
pub(super) struct Callback {
    #[serde(rename = "callback_name")]
    pub(super) name: String,
    #[serde(default, rename = "callback_type")]
    pub(super) kind: Option<CallbackType>,
    #[serde(default, rename = "callback_vars")]
    pub(super) vars: BTreeMap<String, String>,
}
