use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::key_info::access_support::empty_team_lookup;
use betterlite_server_management::key_info::info::info;
use betterlite_server_management::key_info::v2::info_v2;
use betterlite_server_management::proxy_request_contracts::key::KeyRequest;
use chrono::Utc;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use tokio::runtime::Builder;

mod project;
mod support;

#[derive(Clone, Copy, Deserialize)]
enum Route {
    #[serde(rename = "get")]
    Get,
    #[serde(rename = "v2")]
    V2,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Caller {
    role: Option<String>,
    api_key: Option<String>,
    user_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    route: Route,
    caller: Caller,
    key: Option<String>,
    keys: Option<Vec<String>>,
    key_aliases: Option<Vec<String>>,
    live: Option<BTreeMap<String, JsonData>>,
    deleted: Option<BTreeMap<String, JsonData>>,
    #[serde(default)]
    rows: Vec<BTreeMap<String, JsonData>>,
    #[serde(default)]
    alias_rows: Vec<BTreeMap<String, JsonData>>,
    #[serde(default)]
    windows: BTreeMap<String, Decimal>,
    #[serde(default)]
    model_spend: BTreeMap<String, Decimal>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let value = runtime.block_on(scenario(input))?;
        Ok(value)
    }
}

async fn scenario(input: &Input) -> Result<Value, Box<HelperError>> {
    let caller = caller(input)?;
    let source = support::ScriptedSource::new(input);
    let spend = support::ScriptedSpend::new(input);
    let teams = empty_team_lookup();
    let durations = support::OracleDurations;
    let result = match input.route {
        Route::Get => {
            info(
                &source,
                &spend,
                &caller,
                input.key.as_deref(),
                &teams,
                Utc::now(),
                &durations,
            )
            .await
        }
        Route::V2 => {
            let request = request(input)?;
            info_v2(
                &source,
                &spend,
                &caller,
                &request,
                &teams,
                Utc::now(),
                &durations,
            )
            .await
        }
    };
    match result {
        Ok(response) => project::success(&response),
        Err(error) => Ok(project::failure(&error)),
    }
}

fn caller(input: &Input) -> Result<UserAPIKeyAuth, Box<HelperError>> {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    if let Some(role) = &input.caller.role {
        fields.insert(String::from("user_role"), JsonData::String(role.clone()));
    }
    if let Some(api_key) = &input.caller.api_key {
        fields.insert(String::from("api_key"), JsonData::String(api_key.clone()));
    }
    if let Some(user_id) = &input.caller.user_id {
        fields.insert(String::from("user_id"), JsonData::String(user_id.clone()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()
}

fn request(input: &Input) -> Result<KeyRequest, Box<HelperError>> {
    let body = serde_json::json!({
        "keys": input.keys.clone(),
        "key_aliases": input.key_aliases.clone(),
    });
    KeyRequest::from_value(&body).or_value_error()
}
