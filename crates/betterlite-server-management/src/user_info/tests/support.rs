use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::model_budget_values::spend_reads::{CachedSpend, SpendCache};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use rust_decimal::Decimal;

use crate::team_lists::legacy::TeamListResponseObject;
use crate::user_info::UserInfoRequest;
use crate::user_info::source::{AdminRows, UserInfoStore, UserInfoStoreError};
use crate::user_info::teams::{TeamAnswer, TeamServiceError, UserInfoTeamList};

pub fn user(fields: JsonValue) -> LiteLLMUserTable {
    serde_json::from_value(fields).expect("a user fixture decodes")
}

pub fn key(fields: JsonValue) -> LiteLLMVerificationToken {
    serde_json::from_value(fields).expect("a key fixture decodes")
}

pub fn team(fields: JsonValue) -> LiteLLMTeamTable {
    serde_json::from_value(fields).expect("a team fixture decodes")
}

pub fn listed_team(fields: JsonValue) -> TeamListResponseObject {
    TeamListResponseObject {
        team: team(fields),
        team_memberships: Vec::new(),
        keys: Vec::new(),
    }
}

pub fn auth(user_id: Option<&str>, role: Option<&str>) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    if let Some(id) = user_id {
        fields.insert(String::from("user_id"), JsonData::String(id.to_owned()));
    }
    if let Some(selected_role) = role {
        fields.insert(
            String::from("user_role"),
            JsonData::String(selected_role.to_owned()),
        );
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the caller fixture")
}

pub fn request(user_id: Option<&str>, caller: &UserAPIKeyAuth) -> UserInfoRequest {
    UserInfoRequest::new(user_id.map(str::to_owned), caller).expect("the endpoint request")
}

pub fn injected_failure() -> UserInfoStoreError {
    UserInfoStoreError::Decode(
        serde_json::from_str::<JsonData>("{").expect_err("a broken fixture fails to decode"),
    )
}

pub struct FakeStore {
    pub users: Vec<LiteLLMUserTable>,
    pub keys: Vec<LiteLLMVerificationToken>,
    pub teams: Vec<LiteLLMTeamTable>,
    pub admin: AdminRows,
    pub fail_user: bool,
    pub fail_object_permission: bool,
    pub fail_keys: bool,
    pub fail_teams: bool,
    pub calls: Mutex<Vec<String>>,
}

impl Default for FakeStore {
    fn default() -> Self {
        Self {
            users: Vec::new(),
            keys: Vec::new(),
            teams: Vec::new(),
            admin: AdminRows::default(),
            fail_user: false,
            fail_object_permission: false,
            fail_keys: false,
            fail_teams: false,
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl FakeStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn recorded(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, call: String) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }

    fn find_user(
        &self,
        call: &str,
        user_id: &str,
        fail: bool,
    ) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError> {
        self.record(format!("{call}:{user_id}"));
        if fail {
            return Err(injected_failure());
        }
        Ok(self
            .users
            .iter()
            .find(|user| user.user_id == user_id)
            .cloned())
    }
}

#[async_trait]
impl UserInfoStore for FakeStore {
    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError> {
        self.find_user("user", user_id, self.fail_user)
    }

    async fn user_with_object_permission(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError> {
        self.find_user("user_object", user_id, self.fail_object_permission)
    }

    async fn keys(
        &self,
        user_id: &str,
    ) -> Result<Vec<LiteLLMVerificationToken>, UserInfoStoreError> {
        self.record(format!("keys:{user_id}"));
        if self.fail_keys {
            return Err(injected_failure());
        }
        Ok(self
            .keys
            .iter()
            .filter(|key| key.user_id.as_deref() == Some(user_id))
            .cloned()
            .collect())
    }

    async fn teams(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<LiteLLMTeamTable>, UserInfoStoreError> {
        self.record(format!("teams:{}", team_ids.join(",")));
        if self.fail_teams {
            return Err(injected_failure());
        }
        Ok(self
            .teams
            .iter()
            .filter(|team| team_ids.contains(&team.fields.base.team_id))
            .cloned()
            .collect())
    }

    async fn admin_rows(&self) -> Result<AdminRows, UserInfoStoreError> {
        self.record(String::from("admin"));
        Ok(self.admin.clone())
    }
}

pub struct FakeTeams {
    answer: Mutex<Option<TeamAnswer>>,
    pub fail: bool,
    pub calls: Mutex<Vec<Option<String>>>,
}

impl FakeTeams {
    pub fn listed(teams: Vec<TeamListResponseObject>) -> Self {
        Self {
            answer: Mutex::new(Some(TeamAnswer::List(teams))),
            fail: false,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn not_a_list() -> Self {
        Self {
            answer: Mutex::new(Some(TeamAnswer::NotAList)),
            fail: false,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn requested(&self) -> Vec<Option<String>> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl UserInfoTeamList for FakeTeams {
    async fn list_team(&self, user_id: Option<&str>) -> Result<TeamAnswer, TeamServiceError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(user_id.map(str::to_owned));
        if self.fail {
            return Err(TeamServiceError {
                message: String::from("the team service failed"),
            });
        }
        let answer = self
            .answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        Ok(answer.unwrap_or(TeamAnswer::NotAList))
    }
}

pub struct RecordingCache {
    pub keys: Mutex<Vec<String>>,
    pub spend: Decimal,
}

impl RecordingCache {
    pub fn new(spend: Decimal) -> Self {
        Self {
            keys: Mutex::new(Vec::new()),
            spend,
        }
    }

    pub fn recorded(&self) -> Vec<String> {
        self.keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl SpendCache for RecordingCache {
    type Error = Infallible;

    fn redis_batch_get(
        &self,
        keys: &[String],
    ) -> impl Future<Output = Result<Option<BTreeMap<String, CachedSpend>>, Self::Error>> + Send
    {
        self.keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(keys);
        ready(Ok(None))
    }

    fn memory_batch_get(
        &self,
        keys: &[String],
    ) -> impl Future<Output = Option<Vec<Option<CachedSpend>>>> + Send {
        let values = keys
            .iter()
            .map(|_| Some(CachedSpend::Number(self.spend)))
            .collect();
        ready(Some(values))
    }
}

pub struct Hours;

impl betterlite_auth::budget_primitives::window_start::DurationParser for Hours {
    fn seconds(&self, spec: &str, _now: chrono::DateTime<chrono::Utc>) -> Option<i64> {
        (spec == "1h").then_some(3600)
    }
}

pub fn payload(value: JsonValue) -> betterlite_db::identity_rows::Payload {
    serde_json::from_value(value).expect("a payload fixture decodes")
}

pub fn json_data(value: JsonValue) -> JsonData {
    serde_json::from_value(value).expect("a JSON fixture decodes")
}
