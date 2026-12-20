use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::default_user_teams::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::MemberRole;
use rust_decimal::Decimal;

use crate::member_request_contracts::members::OneOrMany;
use crate::user_fields::membership::{TeamAddCall, TeamAddError, TeamMemberAdder};

pub(crate) fn load(source: &str) -> Settings {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
    .sections
    .default_user_teams
}

pub(crate) fn auth(fields: &[(&str, &str)]) -> UserAPIKeyAuth {
    let mut values = BTreeMap::new();
    for (key, value) in fields {
        values.insert((*key).to_owned(), JsonData::String((*value).to_owned()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(values)).unwrap()
}

// B736's proxy_admin_auth: the auth get_user_object builds for the default enrollment
pub(crate) fn proxy_admin() -> UserAPIKeyAuth {
    auth(&[("user_role", "proxy_admin")])
}

pub(crate) fn auth_field(auth: &UserAPIKeyAuth, field: &str) -> Option<String> {
    let encoded = serde_json::to_string(auth).unwrap();
    let parsed: JsonData = serde_json::from_str(&encoded).unwrap();
    let JsonData::Object(mut values) = parsed else {
        return None;
    };
    match values.remove(field) {
        Some(JsonData::String(text)) => Some(text),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        )
        | None => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecordedTeamCall {
    pub team_id: String,
    pub user_id: Option<String>,
    pub user_email: Option<String>,
    pub role: MemberRole,
    pub max_budget_in_team: Option<Decimal>,
    pub caller_user_id: Option<String>,
    pub caller_user_role: Option<String>,
}

// the adder B790 and B808 sit behind: every call is recorded, and one named team can fail
#[derive(Default)]
pub(crate) struct RecordingAdder {
    pub failure_team: Option<String>,
    pub calls: Mutex<Vec<RecordedTeamCall>>,
}

impl RecordingAdder {
    pub(crate) fn recorded(&self) -> Vec<RecordedTeamCall> {
        self.calls.lock().unwrap().clone()
    }
}

fn record_call(call: &TeamAddCall<'_>) -> RecordedTeamCall {
    let (user_id, user_email, role) = match &call.request.member {
        OneOrMany::One(member) => (
            member.base.user_id.clone(),
            member.base.user_email.clone(),
            member.role.clone(),
        ),
        OneOrMany::Many(members) => members.first().map_or_else(
            || (None, None, MemberRole::User),
            |member| {
                (
                    member.base.user_id.clone(),
                    member.base.user_email.clone(),
                    member.role.clone(),
                )
            },
        ),
    };
    RecordedTeamCall {
        team_id: call.request.team_id.clone(),
        user_id,
        user_email,
        role,
        max_budget_in_team: call.request.max_budget_in_team,
        caller_user_id: auth_field(call.caller, "user_id"),
        caller_user_role: auth_field(call.caller, "user_role"),
    }
}

#[async_trait]
impl TeamMemberAdder for RecordingAdder {
    async fn add_member(&self, call: &TeamAddCall<'_>) -> Result<(), TeamAddError> {
        let recorded = record_call(call);
        let fails = self.failure_team.as_deref() == Some(recorded.team_id.as_str());
        self.calls.lock().unwrap().push(recorded);
        if fails {
            return Err(TeamAddError::Other {
                message: "the team is broken".to_owned(),
            });
        }
        Ok(())
    }
}
