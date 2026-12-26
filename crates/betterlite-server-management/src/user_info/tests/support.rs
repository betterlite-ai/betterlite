use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::model_budget_values::spend_reads::{CachedSpend, SpendCache};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use rust_decimal::Decimal;

use crate::team_lists::legacy::TeamListResponseObject;
use crate::user_info::UserInfoRequest;
use crate::user_info::source::{AdminRows, UserInfoStore, UserInfoStoreError};
use crate::user_info::teams::{TeamAnswer, TeamServiceError, UserInfoTeamList};

// serde_json's json! builds through serde_json::Map, which clippy.toml disallows; this one parses the token text
macro_rules! json {
    ($($part:tt)+) => {
        $crate::user_info::tests::support::json_text(stringify!($($part)+))
    };
}
pub(crate) use json;

pub(crate) fn json_text(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("a JSON fixture")
}

pub(crate) fn user(fields: JsonValue) -> LiteLLMUserTable {
    serde_json::from_value(fields).expect("a user fixture decodes")
}

pub(crate) fn key(fields: JsonValue) -> LiteLLMVerificationToken {
    serde_json::from_value(fields).expect("a key fixture decodes")
}

pub(crate) fn team(fields: JsonValue) -> LiteLLMTeamTable {
    serde_json::from_value(fields).expect("a team fixture decodes")
}

pub(crate) fn listed_team(fields: JsonValue) -> TeamListResponseObject {
    TeamListResponseObject {
        team: team(fields),
        team_memberships: Vec::new(),
        keys: Vec::new(),
    }
}

pub(crate) fn auth(user_id: Option<&str>, role: Option<&str>) -> UserAPIKeyAuth {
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

pub(crate) fn request(user_id: Option<&str>, caller: &UserAPIKeyAuth) -> UserInfoRequest {
    UserInfoRequest::new(user_id.map(str::to_owned), caller).expect("the endpoint request")
}

pub(crate) fn injected_failure() -> UserInfoStoreError {
    UserInfoStoreError::Decode(
        serde_json::from_str::<JsonData>("{").expect_err("a broken fixture fails to decode"),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    User,
    ObjectPermission,
    Keys,
    Teams,
}

pub(crate) struct FakeStore {
    pub(crate) users: Vec<LiteLLMUserTable>,
    pub(crate) keys: Vec<LiteLLMVerificationToken>,
    pub(crate) teams: Vec<LiteLLMTeamTable>,
    pub(crate) admin: AdminRows,
    pub(crate) failures: Vec<Failure>,
    pub(crate) calls: Mutex<Vec<String>>,
}

impl Default for FakeStore {
    fn default() -> Self {
        Self {
            users: Vec::new(),
            keys: Vec::new(),
            teams: Vec::new(),
            admin: AdminRows::default(),
            failures: Vec::new(),
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl FakeStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn recorded(&self) -> Vec<String> {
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
        failure: Failure,
    ) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError> {
        self.record(format!("{call}:{user_id}"));
        if self.failures.contains(&failure) {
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
        self.find_user("user", user_id, Failure::User)
    }

    async fn user_with_object_permission(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError> {
        self.find_user("user_object", user_id, Failure::ObjectPermission)
    }

    async fn keys(
        &self,
        user_id: &str,
    ) -> Result<Vec<LiteLLMVerificationToken>, UserInfoStoreError> {
        self.record(format!("keys:{user_id}"));
        if self.failures.contains(&Failure::Keys) {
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
        if self.failures.contains(&Failure::Teams) {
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

pub(crate) struct FakeTeams {
    answer: Mutex<Option<TeamAnswer>>,
    fail: bool,
    calls: Mutex<Vec<Option<String>>>,
}

impl FakeTeams {
    pub(crate) fn listed(teams: Vec<TeamListResponseObject>) -> Self {
        Self {
            answer: Mutex::new(Some(TeamAnswer::List(teams))),
            fail: false,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn not_a_list() -> Self {
        Self {
            answer: Mutex::new(Some(TeamAnswer::NotAList)),
            fail: false,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn failed() -> Self {
        Self {
            answer: Mutex::new(None),
            fail: true,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn requested(&self) -> Vec<Option<String>> {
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
            return Err(TeamServiceError::Message(String::from(
                "the team service failed",
            )));
        }
        let answer = self
            .answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        Ok(answer.unwrap_or(TeamAnswer::NotAList))
    }
}

pub(crate) struct RecordingCache {
    pub(crate) keys: Mutex<Vec<String>>,
    pub(crate) spend: Decimal,
}

impl RecordingCache {
    pub(crate) fn new(spend: Decimal) -> Self {
        Self {
            keys: Mutex::new(Vec::new()),
            spend,
        }
    }

    pub(crate) fn recorded(&self) -> Vec<String> {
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

pub(crate) struct Hours;

impl DurationParser for Hours {
    fn seconds(&self, spec: &str, _now: chrono::DateTime<chrono::Utc>) -> Option<i64> {
        (spec == "1h").then_some(3600)
    }
}

pub(crate) fn payload(value: JsonValue) -> Payload {
    serde_json::from_value(value).expect("a payload fixture decodes")
}

pub(crate) fn json_data(value: JsonValue) -> JsonData {
    serde_json::from_value(value).expect("a JSON fixture decodes")
}
