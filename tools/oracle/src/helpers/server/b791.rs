use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::key_info::spend::OwnedDurations;
use betterlite_server_management::team_info::NoSpendCache;
use betterlite_server_management::team_lists::legacy::TeamListResponseObject;
use betterlite_server_management::user_contracts::decode_user_info_query;
use betterlite_server_management::user_info::error::UserInfoError;
use betterlite_server_management::user_info::source::{
    AdminRows, UserInfoStore, UserInfoStoreError, decode_admin_rows,
};
use betterlite_server_management::user_info::teams::{
    TeamAnswer, TeamServiceError, UserInfoTeamList,
};
use betterlite_server_management::user_info::{UserInfoRequest, v1, v2};
use chrono::Utc;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use url::form_urlencoded;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    endpoint: Endpoint,
    #[serde(default)]
    caller: Caller,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    database: bool,
    #[serde(default)]
    users: Vec<Value>,
    #[serde(default)]
    keys: Vec<Value>,
    #[serde(default)]
    teams: Vec<Value>,
    #[serde(default)]
    admin_rows: Option<Value>,
    #[serde(default)]
    listed_teams: Vec<Value>,
    #[serde(default)]
    listed_failure: Option<String>,
    #[serde(default)]
    master_key_hash: Option<String>,
    #[serde(default)]
    disable_master_key_return: bool,
}

#[derive(Debug, Clone, Copy, Deserialize)]
enum Endpoint {
    #[serde(rename = "v1")]
    V1,
    #[serde(rename = "v2")]
    V2,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Caller {
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    user_role: Option<String>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().build()?;
        let answers = input
            .calls
            .iter()
            .map(|call| runtime.block_on(answer(call)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Value::Array(answers))
    }
}

async fn answer(call: &Call) -> HelperResult {
    let auth = caller_key(&call.caller)?;
    let request = match UserInfoRequest::new(bound_user_id(call.query.as_deref()), &auth) {
        Ok(request) => {
            request.with_master_key(call.master_key_hash.clone(), call.disable_master_key_return)
        }
        Err(error) => return Ok(raised(&error)),
    };
    let store = store_of(call)?;
    let durations = OwnedDurations {
        zones: TimeZoneDatabase::from_env(),
    };
    let runtime = BudgetRuntime {
        durations: &durations,
        now: Utc::now(),
    };
    match call.endpoint {
        Endpoint::V1 => v1_answer(store.as_ref(), call, runtime, &request).await,
        Endpoint::V2 => {
            match v2::user_info_v2(store.as_ref(), None::<&NoSpendCache>, runtime, &request).await {
                Ok(response) => Ok(serde_json::to_value(response)?),
                Err(error) => Ok(raised(&error)),
            }
        }
    }
}

async fn v1_answer(
    store: Option<&FakeStore>,
    call: &Call,
    runtime: BudgetRuntime<'_>,
    request: &UserInfoRequest,
) -> HelperResult {
    let teams = FakeTeams::new(call)?;
    match v1::user_info(store, &teams, None::<&NoSpendCache>, runtime, request).await {
        Ok(response) => Ok(serde_json::to_value(response)?),
        Err(error) => Ok(raised(&error)),
    }
}

// the raw query binds through Starlette's parser, then B2334 reparses only a space-bearing value
fn bound_user_id(query: Option<&str>) -> Option<String> {
    let raw = query.unwrap_or_default();
    let values = form_urlencoded::parse(raw.as_bytes())
        .into_owned()
        .collect::<IndexMap<String, String>>();
    decode_user_info_query(raw, values.get("user_id").map(String::as_str))
}

fn caller_key(caller: &Caller) -> Result<UserAPIKeyAuth, Box<HelperError>> {
    let mut fields = BTreeMap::new();
    if let Some(user_id) = &caller.user_id {
        fields.insert(String::from("user_id"), JsonData::String(user_id.clone()));
    }
    if let Some(role) = &caller.user_role {
        fields.insert(String::from("user_role"), JsonData::String(role.clone()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()
}

fn store_of(call: &Call) -> Result<Option<FakeStore>, Box<HelperError>> {
    if !call.database {
        return Ok(None);
    }
    let mut users = Vec::new();
    for value in &call.users {
        users.push(serde_json::from_value::<LiteLLMUserTable>(value.clone())?);
    }
    let keys = call
        .keys
        .iter()
        .map(|value| serde_json::from_value::<LiteLLMVerificationToken>(value.clone()))
        .collect::<Result<Vec<_>, _>>()?;
    let teams: Vec<LiteLLMTeamTable> = call
        .teams
        .iter()
        .map(|value| serde_json::from_value(value.clone()))
        .collect::<Result<_, _>>()?;
    let admin = match &call.admin_rows {
        Some(value) => {
            let row: JsonData = serde_json::from_value(value.clone())?;
            decode_admin_rows(&JsonData::Array(vec![row])).or_value_error()?
        }
        None => AdminRows::default(),
    };
    Ok(Some(FakeStore {
        users,
        keys,
        teams,
        admin,
    }))
}

// the two projections' errors travel as the exception handle_exception_on_proxy would answer
fn raised(error: &UserInfoError) -> Value {
    json!({
        "raised": {
            "status_code": error.http_status().map_or(500_i64, i64::from),
            "error": error.proxy_exception().to_body(),
        }
    })
}

struct FakeStore {
    users: Vec<LiteLLMUserTable>,
    keys: Vec<LiteLLMVerificationToken>,
    teams: Vec<LiteLLMTeamTable>,
    admin: AdminRows,
}

#[async_trait]
impl UserInfoStore for FakeStore {
    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError> {
        self.user_with_object_permission(user_id).await
    }

    async fn user_with_object_permission(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError> {
        let mut found = None;
        for row in &self.users {
            if row.user_id == user_id {
                found = Some(row.clone());
                break;
            }
        }
        Ok(found)
    }

    async fn keys(
        &self,
        user_id: &str,
    ) -> Result<Vec<LiteLLMVerificationToken>, UserInfoStoreError> {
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
        let mut selected = Vec::new();
        for team in &self.teams {
            if team_ids.contains(&team.fields.base.team_id) {
                selected.push(team.clone());
            }
        }
        Ok(selected)
    }

    async fn admin_rows(&self) -> Result<AdminRows, UserInfoStoreError> {
        Ok(self.admin.clone())
    }
}

// the scripted B813 team service: the listed projections, or the one failure V1 re-raises
struct FakeTeams {
    listed: Vec<LiteLLMTeamTable>,
    failure: Option<String>,
}

impl FakeTeams {
    fn new(call: &Call) -> Result<Self, Box<HelperError>> {
        let mut listed = Vec::new();
        for value in &call.listed_teams {
            listed.push(serde_json::from_value::<LiteLLMTeamTable>(value.clone())?);
        }
        Ok(Self {
            listed,
            failure: call.listed_failure.clone(),
        })
    }
}

#[async_trait]
impl UserInfoTeamList for FakeTeams {
    async fn list_team(&self, _user_id: Option<&str>) -> Result<TeamAnswer, TeamServiceError> {
        if let Some(message) = &self.failure {
            return Err(TeamServiceError {
                message: message.clone(),
            });
        }
        let entries = self
            .listed
            .iter()
            .map(|team| TeamListResponseObject {
                team: team.clone(),
                team_memberships: Vec::new(),
                keys: Vec::new(),
            })
            .collect();
        Ok(TeamAnswer::List(entries))
    }
}
