use std::collections::BTreeMap;
use std::panic::Location;
use std::path::PathBuf;

use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_reporting::safe_proxy_config::ProxyConfigSnapshot;
use betterlite_server::api::proxy_diagnostics::BugReportNotices;
use betterlite_server::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use betterlite_server_base::error_body::denial_response;
use betterlite_server_management::key_info::spend::OwnedDurations;
use betterlite_server_management::team_info::NoSpendCache;
use betterlite_server_management::user_contracts::decode_user_info_query;
use betterlite_server_management::user_info::error::UserInfoError;
use betterlite_server_management::user_info::{UserInfoRequest, v1, v2};
use chrono::Utc;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use url::form_urlencoded;

mod store;
mod teams;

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
    users: Vec<LiteLLMUserTable>,
    #[serde(default)]
    keys: Vec<LiteLLMVerificationToken>,
    #[serde(default)]
    teams: Vec<LiteLLMTeamTable>,
    #[serde(default)]
    admin_rows: Option<store::AdminRowsInput>,
    #[serde(default)]
    listed_teams: Vec<LiteLLMTeamTable>,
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
        Err(error) => return raised(&error).await,
    };
    let store = store::store_of(call);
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
                Err(error) => raised(&error).await,
            }
        }
    }
}

async fn v1_answer(
    store: Option<&store::FakeStore>,
    call: &Call,
    runtime: BudgetRuntime<'_>,
    request: &UserInfoRequest,
) -> HelperResult {
    let teams = teams::FakeTeams::new(call);
    match v1::user_info(store, &teams, None::<&NoSpendCache>, runtime, request).await {
        Ok(response) => Ok(serde_json::to_value(response)?),
        Err(error) => raised(&error).await,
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

// the two projections' errors travel through the production B2400 conversion the route applies
async fn raised(error: &UserInfoError) -> HelperResult {
    let message = error.to_string();
    let location = Location::caller();
    let caught = error.http_status().map_or_else(
        || {
            CaughtException::Failure(FailureFacts {
                message: &message,
                exception_type: "internal_server_error",
                status_code: None,
                param: None,
                database_error: None,
                location,
            })
        },
        |status_code| {
            CaughtException::Http(HttpFailure {
                status_code,
                detail: message.clone(),
            })
        },
    );
    let notices = BugReportNotices {
        enabled: false,
        snapshot: ProxyConfigSnapshot::default(),
        dockerenv: PathBuf::new(),
    };
    let exception = handle_exception_on_proxy(caught, None, &notices, None);
    let response = denial_response(&exception);
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .or_value_error()?;
    let body: Value = serde_json::from_slice(&bytes)?;
    let error_body = body.get("error").cloned().unwrap_or(Value::Null);
    Ok(json!({
        "raised": {
            "status_code": status,
            "error": error_body,
        }
    }))
}
