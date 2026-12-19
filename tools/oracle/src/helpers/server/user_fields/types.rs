use std::collections::BTreeMap;

use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use serde::Deserialize;
use serde_json::Number;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub calls: Vec<Call>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DuplicateKind {
    Email,
    Id,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FailureKind {
    Success,
    HttpKnown,
    HttpOther,
    ProxyDuplicate,
    OtherSubstring,
    Unexpected,
}

// one call selects one owned helper; every call reports one outcome
#[derive(Deserialize)]
#[serde(tag = "function", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Call {
    Password {
        data: BTreeMap<String, JsonData>,
        prevalidated: bool,
    },
    StripPassword {
        response: JsonData,
    },
    NewUser {
        data: BTreeMap<String, JsonData>,
        user_role: Option<UserRole>,
        defaults: Option<BTreeMap<String, JsonData>>,
        max_budget: Option<Number>,
        budget_duration: Option<String>,
    },
    Duplicate {
        field: DuplicateKind,
        value: Option<String>,
        stored: Option<String>,
        connected: bool,
    },
    TeamAdd {
        user_id: String,
        caller: String,
        team_id: String,
        failure: FailureKind,
    },
    FetchTeams {
        user_id: String,
        teams: Option<Vec<String>>,
    },
    TeamFromList {
        teams: Option<Vec<LiteLLMTeamTable>>,
        team_id: String,
    },
    OrgAdmin {
        user: Option<Box<LiteLLMUserTable>>,
        organization_id: String,
    },
}
