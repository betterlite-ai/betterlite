use std::collections::BTreeMap;

use betterlite_auth::auth_cached_sessions::request::{
    CachedSessionDependencies, CachedSessionOutcome, CachedSessionRequest,
};
use betterlite_auth::auth_cached_sessions::session::cached_session;
use betterlite_auth::auth_errors::conversion::{as_proxy_exception, other_message_exception};
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::source_auth::source_identity;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use chrono::DateTime;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;

mod ports;

#[derive(Deserialize)]
pub(crate) struct Input {
    minimum_custom_key_length: i64,
    scenarios: Vec<Scenario>,
}

#[derive(Deserialize)]
pub(crate) struct Scenario {
    presented: String,
    #[serde(default)]
    master_key: Option<String>,
    #[serde(default)]
    ui_login: Option<bool>,
    database: bool,
    #[serde(default)]
    max_end_user_budget_id: Option<String>,
    #[serde(default)]
    token: Option<BTreeMap<String, JsonData>>,
    #[serde(default)]
    blob_token: Option<BTreeMap<String, JsonData>>,
    #[serde(default)]
    end_user: Option<LiteLLMEndUserTable>,
    #[serde(default)]
    default_budget: Option<LiteLLMBudgetTable>,
    #[serde(default)]
    end_user_budget_error: Option<BudgetScript>,
    #[serde(default)]
    team: Option<LiteLLMTeamTableCachedObj>,
    #[serde(default)]
    refreshed_token: Option<BTreeMap<String, JsonData>>,
    #[serde(default)]
    user_header: Option<String>,
    now: String,
}

#[derive(Clone, Deserialize)]
struct BudgetScript {
    message: String,
    #[serde(default)]
    status_code: Option<u16>,
    llm_provider: String,
}

struct Ports {
    token: Option<UserAPIKeyAuth>,
    blob: Option<UserAPIKeyAuth>,
    end_user: Option<LiteLLMEndUserTable>,
    budget_error: Option<BudgetScript>,
    default_budget: Option<LiteLLMBudgetTable>,
    team: Option<LiteLLMTeamTableCachedObj>,
    refreshed: Option<UserAPIKeyAuth>,
    database: bool,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let answers = input
            .scenarios
            .iter()
            .map(|scenario| runtime.block_on(observe(scenario, input.minimum_custom_key_length)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({"scenarios": answers}))
    }
}

async fn observe(
    scenario: &Scenario,
    minimum_custom_key_length: i64,
) -> Result<Value, Box<HelperError>> {
    let ports = build_ports(scenario)?;
    let master = scenario
        .master_key
        .as_deref()
        .map(|key| SecretString::from(key.to_owned()));
    let presented = SecretString::from(scenario.presented.clone());
    let now = DateTime::parse_from_rfc3339(&scenario.now).or_value_error()?;
    let request = CachedSessionRequest {
        api_key: &presented,
        resolved_token: None,
        raw_end_user_id: scenario.user_header.as_deref(),
        parent_otel_span: None,
        now,
    };
    let deps = CachedSessionDependencies {
        end_user_ids: &ports,
        prefetch: &ports,
        end_users: &ports,
        tokens: &ports,
        has_database: scenario.database,
        ui_login: scenario.ui_login,
        max_end_user_budget_id: scenario.max_end_user_budget_id.as_deref(),
        minimum_custom_key_length,
        master_key: master.as_ref(),
    };
    match cached_session(&deps, &request).await {
        Ok(outcome) => observe_outcome(&outcome, &scenario.presented),
        Err(failure) => Ok(denied(as_proxy_exception(failure.as_ref()).exception())),
    }
}

fn build_ports(scenario: &Scenario) -> Result<Ports, Box<HelperError>> {
    Ok(Ports {
        token: input_token(scenario.token.as_ref())?,
        blob: input_token(scenario.blob_token.as_ref())?,
        end_user: scenario.end_user.clone(),
        budget_error: scenario.end_user_budget_error.clone(),
        default_budget: scenario.default_budget.clone(),
        team: scenario.team.clone(),
        refreshed: input_token(scenario.refreshed_token.as_ref())?,
        database: scenario.database,
    })
}

fn input_token(
    fields: Option<&BTreeMap<String, JsonData>>,
) -> Result<Option<UserAPIKeyAuth>, Box<HelperError>> {
    fields.map_or_else(
        || Ok(None),
        |values| {
            Ok(Some(
                UserAPIKeyAuth::construct(AuthInput::Dict(values.clone())).or_value_error()?,
            ))
        },
    )
}

fn observe_outcome(
    outcome: &CachedSessionOutcome,
    presented: &str,
) -> Result<Value, Box<HelperError>> {
    if let Some(token) = outcome.token.as_ref() {
        return allowed(token);
    }
    if outcome.is_master_key_valid {
        return Ok(json!({"outcome": "master-key-valid"}));
    }
    // an sk- key that resolved nowhere answers token_not_found_in_db; anything else fails the malformed-key check first
    if presented.starts_with("sk-") {
        let failure = KeyLookupError::MissingKey {
            key: presented.to_owned(),
        }
        .failure();
        return Ok(denied(as_proxy_exception(&failure).exception()));
    }
    Ok(denied(&other_message_exception(
        "betterlite Virtual Key expected. Received=<redacted>, expected to start with 'sk-'.",
    )))
}

fn allowed(token: &UserAPIKeyAuth) -> Result<Value, Box<HelperError>> {
    let value = serde_json::to_value(token).or_value_error()?;
    Ok(json!({
        "outcome": "allowed",
        "user_role": value.get("user_role").map_or(Value::Null, Clone::clone),
        "via_virtual_key": source_identity(token).via_virtual_key,
        "end_user_id": value.get("end_user_id").map_or(Value::Null, Clone::clone),
        "end_user_tpm_limit": value.get("end_user_tpm_limit").map_or(Value::Null, Clone::clone),
        "end_user_rpm_limit": value.get("end_user_rpm_limit").map_or(Value::Null, Clone::clone),
        "end_user_tpd_limit": value.get("end_user_tpd_limit").map_or(Value::Null, Clone::clone),
        "end_user_max_budget": value.get("end_user_max_budget").map_or(Value::Null, Clone::clone),
        "allowed_model_region": value.get("allowed_model_region").map_or(Value::Null, Clone::clone),
        "has_end_user_object_permission": value
            .get("end_user_object_permission")
            .is_some_and(|permission| !permission.is_null()),
        "team_alias": value.get("team_alias").map_or(Value::Null, Clone::clone),
        "team_models": value.get("team_models").map_or(Value::Null, Clone::clone),
        "team_blocked": value.get("team_blocked").map_or(Value::Null, Clone::clone),
        "team_spend": value.get("team_spend").map_or(Value::Null, Clone::clone),
        "team_max_budget": value.get("team_max_budget").map_or(Value::Null, Clone::clone),
        "team_tpm_limit": value.get("team_tpm_limit").map_or(Value::Null, Clone::clone),
    }))
}

fn denied(exception: &ProxyException) -> Value {
    json!({
        "outcome": "denied",
        "error": {
            "type": exception.error_type,
            "param": exception.param,
            "code": exception.code,
            "message": exception.message,
        },
    })
}
