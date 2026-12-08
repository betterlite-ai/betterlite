use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::member_row_write::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::member_identity::error::MemberIdentityError;
use crate::member_identity::tables::MemberIdentityTables;
use crate::member_row_write::fixtures::rows::stored_user;

pub(crate) mod writes;

fn from_json<T, Source>(source: Source) -> T
where
    T: DeserializeOwned,
    Source: Serialize,
{
    serde_json::from_value(serde_json::to_value(source).unwrap()).unwrap()
}

pub(crate) fn member(user_id: Option<&str>, user_email: Option<&str>) -> Member {
    Member {
        base: MemberBase {
            user_id: user_id.map(str::to_owned),
            user_email: user_email.map(str::to_owned),
        },
        role: MemberRole::User,
    }
}

pub(crate) fn user(user_id: &str, user_email: Option<&str>) -> LiteLLMUserTable {
    stored_user(user_id, user_email, Vec::new())
}

#[derive(Serialize)]
struct TeamJson<'team> {
    team_id: &'team str,
    members_with_roles: &'team [Member],
    #[serde(skip_serializing_if = "Option::is_none")]
    default_team_member_models: Option<&'team [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<&'team BTreeMap<String, JsonData>>,
}

pub(crate) fn team(
    team_id: &str,
    roster: &[Member],
    defaults: Option<&[String]>,
    metadata: Option<&BTreeMap<String, JsonData>>,
) -> LiteLLMTeamTable {
    from_json(TeamJson {
        team_id,
        members_with_roles: roster,
        default_team_member_models: defaults,
        metadata,
    })
}

pub(crate) const fn settings() -> Settings {
    Settings {
        max_internal_user_budget: None,
        internal_user_budget_duration: None,
    }
}

pub(crate) fn auth(fields: &[(&str, &str)]) -> UserAPIKeyAuth {
    let input: BTreeMap<String, JsonData> = fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), JsonData::String((*value).to_owned())))
        .collect();
    UserAPIKeyAuth::construct(AuthInput::Dict(input)).unwrap()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IdentityCall {
    UserById(String),
    UsersByIds(Vec<String>),
    UsersByEmail(String),
    UserByEmailInsensitive(String),
}

// the four user reads populate_member_identity and the id pre-resolution issue, over fixed rows
#[derive(Default)]
pub(crate) struct FakeIdentityTables {
    users: Vec<LiteLLMUserTable>,
    calls: Mutex<Vec<IdentityCall>>,
}

impl FakeIdentityTables {
    pub(crate) const fn with_users(users: Vec<LiteLLMUserTable>) -> Self {
        Self {
            users,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn calls(&self) -> Vec<IdentityCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl MemberIdentityTables for FakeIdentityTables {
    async fn user_by_id(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, MemberIdentityError> {
        self.calls
            .lock()
            .unwrap()
            .push(IdentityCall::UserById(user_id.to_owned()));
        Ok(self
            .users
            .iter()
            .find(|row| row.user_id == user_id)
            .cloned())
    }

    async fn users_by_ids(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, MemberIdentityError> {
        self.calls
            .lock()
            .unwrap()
            .push(IdentityCall::UsersByIds(user_ids.to_vec()));
        Ok(self
            .users
            .iter()
            .filter(|row| user_ids.contains(&row.user_id))
            .cloned()
            .collect())
    }

    async fn users_by_email(
        &self,
        email: &str,
    ) -> Result<Vec<LiteLLMUserTable>, MemberIdentityError> {
        self.calls
            .lock()
            .unwrap()
            .push(IdentityCall::UsersByEmail(email.to_owned()));
        Ok(self
            .users
            .iter()
            .filter(|row| row.user_email.as_deref() == Some(email))
            .cloned()
            .collect())
    }

    async fn user_by_email_insensitive(
        &self,
        email: &str,
    ) -> Result<Option<LiteLLMUserTable>, MemberIdentityError> {
        self.calls
            .lock()
            .unwrap()
            .push(IdentityCall::UserByEmailInsensitive(email.to_owned()));
        Ok(self
            .users
            .iter()
            .find(|row| {
                row.user_email
                    .as_deref()
                    .is_some_and(|stored| stored.eq_ignore_ascii_case(email))
            })
            .cloned())
    }
}
