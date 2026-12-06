use axum::http::StatusCode;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::error_body::unauthenticated;
use betterlite_server_management::model_group_budget::budget::BudgetClock;
use betterlite_server_management::model_group_budget::errors::BudgetRouteError;
use betterlite_server_management::model_group_budget::handlers::{
    BudgetActor, clear_budget, read_budget, set_budget,
};
use betterlite_server_management::model_group_budget::request::decode_access_group_budget;
use betterlite_server_management::model_group_budget::testing::{
    Failures, LinkState, RecordingCache, ScriptedDatabase, ScriptedState, lock,
};
use betterlite_server_management::model_group_data::errors::HttpFailure;
use betterlite_server_management::model_group_data::types::{BudgetRow, DeploymentRow};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::runtime::Builder;

use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

// the clock the Python helper freezes too, so a recomputed budget_reset_at compares exactly
const FROZEN_NOW_SECONDS: i64 = 1_777_593_600;

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    method: Method,
    access_group: String,
    #[serde(default)]
    body: Option<String>,
    authenticated: bool,
    database: Option<Database>,
    caller: Caller,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Method {
    Get,
    Put,
    Delete,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Caller {
    #[serde(default)]
    user_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Database {
    #[serde(default)]
    deployments: Vec<Deployment>,
    #[serde(default)]
    budgets: Vec<BudgetRow>,
    #[serde(default)]
    links: Vec<LinkState>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Deployment {
    model_id: String,
    model_name: String,
    #[serde(default)]
    access_groups: Vec<String>,
}

impl Deployment {
    fn row(&self) -> DeploymentRow {
        let mut model_info = JsonObject::new();
        let groups = self
            .access_groups
            .iter()
            .map(|group| Json::Text(group.clone()))
            .collect();
        model_info.insert("access_groups".to_owned(), Json::List(groups));
        DeploymentRow {
            model_id: self.model_id.clone(),
            model_name: self.model_name.clone(),
            model_info: Some(Json::Object(model_info)),
        }
    }
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let answers = runtime.block_on(answers(input))?;
        Ok(Value::Array(answers))
    }
}

async fn answers(input: &Input) -> Result<Vec<Value>, Box<HelperError>> {
    let mut answers = Vec::new();
    for call in &input.calls {
        answers.push(answer(call).await?);
    }
    Ok(answers)
}

async fn answer(call: &Call) -> Result<Value, Box<HelperError>> {
    let database = scripted(call);
    let cache = RecordingCache::default();
    let outcome = if call.authenticated {
        run_call(call, &database, &cache).await
    } else {
        unauthenticated_answer().await
    };
    let (status, body) = outcome;
    let tables = lock(&database.tables);
    let effects = serde_json::to_value(&tables.effects).or_value_error()?;
    let state = serde_json::to_value(ScriptedState::from_tables(&tables.budgets, &tables.links))
        .or_value_error()?;
    Ok(json!({
        "status": status.as_u16(),
        "body": body,
        "effects": effects,
        "state": state,
    }))
}

// the route's auth gate answers before body parsing and before the database check
async fn unauthenticated_answer() -> (StatusCode, Value) {
    let response = unauthenticated();
    let status = response.status();
    let Ok(bytes) = axum::body::to_bytes(response.into_body(), usize::MAX).await else {
        return (status, Value::Null);
    };
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn scripted(call: &Call) -> ScriptedDatabase {
    let Some(database) = &call.database else {
        return ScriptedDatabase::new(Vec::new(), Vec::new(), Vec::new(), Failures::default());
    };
    let deployments = database.deployments.iter().map(Deployment::row).collect();
    ScriptedDatabase::new(
        deployments,
        database.budgets.clone(),
        database.links.clone(),
        Failures::default(),
    )
}

async fn run_call(
    call: &Call,
    database: &ScriptedDatabase,
    cache: &RecordingCache,
) -> (StatusCode, Value) {
    match call.method {
        Method::Get => {
            if call.database.is_none() {
                return failure(database_missing());
            }
            match read_budget(database, &call.access_group).await {
                Ok(response) => answered(response),
                Err(error) => failure(error),
            }
        }
        Method::Put => {
            let request = match decode_access_group_budget(
                call.body.as_deref().unwrap_or_default().as_bytes(),
            ) {
                Ok(request) => request,
                Err(error) => return failure(error),
            };
            if call.database.is_none() {
                return failure(database_missing());
            }
            let actor = BudgetActor {
                user_id: call.caller.user_id.as_deref(),
                admin_name: LITELLM_PROXY_ADMIN_NAME,
            };
            let settings = BudgetResetSettings::default();
            let timezones = jiff::tz::TimeZoneDatabase::from_env();
            let clock = BudgetClock {
                now: DateTime::<Utc>::from_timestamp(FROZEN_NOW_SECONDS, 0)
                    .unwrap_or(DateTime::<Utc>::UNIX_EPOCH),
                reset: &settings,
                database: &timezones,
            };
            match set_budget(
                database,
                database,
                cache,
                &call.access_group,
                &request,
                &actor,
                clock,
            )
            .await
            {
                Ok(response) => answered(response),
                Err(error) => failure(error),
            }
        }
        Method::Delete => {
            if call.database.is_none() {
                return failure(database_missing());
            }
            match clear_budget(database, cache, &call.access_group).await {
                Ok(response) => answered(response),
                Err(error) => failure(error),
            }
        }
    }
}

fn answered<Body>(body: Body) -> (StatusCode, Value)
where
    Body: Serialize,
{
    match serde_json::to_value(body) {
        Ok(value) => (StatusCode::OK, value),
        Err(_error) => (StatusCode::INTERNAL_SERVER_ERROR, Value::Null),
    }
}

fn failure(error: BudgetRouteError) -> (StatusCode, Value) {
    let status = error.status();
    match serde_json::to_value(error.into_body()) {
        Ok(value) => (status, value),
        Err(_error) => (status, Value::Null),
    }
}

fn database_missing() -> BudgetRouteError {
    BudgetRouteError::Http(HttpFailure {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Database not connected.".to_owned(),
    })
}
