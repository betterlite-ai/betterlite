use betterlite_auth::user_roles::UserRole;
use betterlite_db::team_rows::member::MemberRole;
use betterlite_models::decisions::Json;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(crate) steps: Vec<Step>,
}

// A bool on the wire; the newtype keeps struct_excessive_bools off the case input.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(transparent)]
pub(crate) struct Flag(pub(crate) bool);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Step {
    pub(crate) function: Function,
    pub(crate) team_id: String,
    pub(crate) caller: Caller,
    pub(crate) team: Option<TeamCase>,
    pub(crate) database: Flag,
    pub(crate) find_failure: Option<Failure>,
    pub(crate) update_failure: Option<Failure>,
    pub(crate) update_missing: Flag,
    pub(crate) changed_by: Option<String>,
    pub(crate) stored_encrypted: Flag,
    pub(crate) org_admin: Flag,
}

// the endpoint a step calls
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Function {
    Disable,
    Get,
}

// the failure the fake store raises, matching the exception the LiteLLM helper's fake raises
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Failure {
    Http,
    Proxy,
    Runtime,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Caller {
    pub(crate) user_id: Option<String>,
    pub(crate) user_role: Option<UserRole>,
    pub(crate) api_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TeamCase {
    pub(crate) team_id: String,
    pub(crate) organization_id: Option<String>,
    pub(crate) metadata: Json,
    pub(crate) members_with_roles: Vec<MemberCase>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MemberCase {
    pub(crate) user_id: Option<String>,
    pub(crate) user_email: Option<String>,
    pub(crate) role: MemberRole,
}
