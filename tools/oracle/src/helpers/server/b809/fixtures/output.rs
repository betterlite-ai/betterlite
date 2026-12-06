use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::team_member_resets::error::ResetError;
use betterlite_server_management::team_member_resets::fixtures::fakes::{
    FakeAccess, FakeDb, FakeDefaults, FakeInvalidation, FakeTeams,
};
use betterlite_server_management::team_member_resets::fixtures::harness::Harness;
use betterlite_server_management::team_member_resets::fixtures::rows::{
    membership_object, team_object,
};
use betterlite_server_management::team_member_resets::request::reset_spend_target;
use betterlite_server_management::team_member_resets::service::{
    BudgetResetResponse, SpendResetResponse,
};
use rust_decimal::prelude::ToPrimitive as _;
use serde::Serialize;
use serde_json::json;
use tokio::runtime::Builder;

use super::input::{Endpoint, Input, Role};

pub(super) fn answer(input: &Input) -> HelperResult {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .or_value_error()?;
    let rendered = runtime.block_on(dispatch(input))?;
    Ok(serde_json::to_value(rendered)?)
}

async fn dispatch(input: &Input) -> Result<Answer, Box<HelperError>> {
    match input.endpoint {
        Endpoint::Spend => spend(input).await,
        Endpoint::Budget => budget(input).await,
    }
}

async fn spend(input: &Input) -> Result<Answer, Box<HelperError>> {
    // FastAPI validates ResetSpendRequest before the handler runs, so a contract failure never
    // reaches the database or team checks.
    let target = match reset_spend_target(&input.body) {
        Ok(target) => target,
        Err(error) => return Ok(Answer::from_error(&error, None)),
    };
    let harness = build_harness(input)?;
    let caller = team_caller(input);
    match harness
        .spend(&caller, &input.team_id, &input.user_id, target)
        .await
    {
        Ok(response) => Answer::from_spend(&response, &harness),
        Err(error) => Ok(Answer::from_error(&error, Some(&harness))),
    }
}

async fn budget(input: &Input) -> Result<Answer, Box<HelperError>> {
    let harness = build_harness(input)?;
    let caller = team_caller(input);
    match harness
        .budget(&caller, &input.team_id, &input.user_id)
        .await
    {
        Ok(response) => Answer::from_budget(&response, &harness),
        Err(error) => Ok(Answer::from_error(&error, Some(&harness))),
    }
}

fn team_caller(input: &Input) -> TeamCaller {
    TeamCaller {
        user_id: input.caller.user_id.clone(),
        user_role: input.caller.user_role.map(Role::user_role),
        team_id: None,
        team_service_account: false,
    }
}

fn build_harness(input: &Input) -> Result<Harness, Box<HelperError>> {
    let metadata = match input.team.member_budget_id.as_ref() {
        Some(budget_id) => BTreeMap::from([(
            "team_member_budget_id".to_owned(),
            JsonData::String(budget_id.clone()),
        )]),
        None => BTreeMap::new(),
    };
    let membership = input.membership.as_ref().map(|seed| {
        membership_object(
            &input.user_id,
            &input.team_id,
            seed.spend,
            seed.budget_id.as_deref(),
            seed.max_budget,
        )
    });
    let budgets: Vec<&str> = input.budgets.iter().map(String::as_str).collect();
    let team = team_object(&input.team_id, Some(metadata))?;
    Ok(Harness {
        teams: FakeTeams::new(Some(team)),
        access: FakeAccess::new(input.allowed),
        db: FakeDb::new(membership).with_budgets(&budgets),
        defaults: FakeDefaults::new(input.team.member_budget_id.as_deref()),
        invalidation: FakeInvalidation::new(),
        database: input.database,
    })
}

// The member spend write, the budget link, the rows read and the published counter.
#[derive(Debug, Default, Serialize)]
struct Effects {
    spend_writes: Vec<Option<f64>>,
    budget_writes: Vec<Option<String>>,
    budget_reads: Vec<String>,
    member_reads: Vec<bool>,
    counter: Option<f64>,
}

impl Effects {
    fn of(harness: &Harness) -> Self {
        let spend_writes = lock(&harness.db.spend_writes)
            .clone()
            .into_iter()
            .map(|amount| amount.to_f64())
            .collect();
        let published = *lock(&harness.invalidation.counter);
        Self {
            spend_writes,
            budget_writes: lock(&harness.db.budget_writes).clone(),
            budget_reads: lock(&harness.db.budget_reads).clone(),
            member_reads: lock(&harness.db.member_reads).clone(),
            counter: published.and_then(|amount| amount.to_f64()),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

// The handler's response, its detail and the effects LiteLLM's collaborators received.
#[derive(Debug, Serialize)]
struct Answer {
    status: u16,
    detail: JsonValue,
    #[serde(flatten)]
    effects: Effects,
}

impl Answer {
    fn from_spend(
        response: &SpendResetResponse,
        harness: &Harness,
    ) -> Result<Self, Box<HelperError>> {
        Ok(Self {
            status: 200_u16,
            detail: serde_json::to_value(response)?,
            effects: Effects::of(harness),
        })
    }

    fn from_budget(
        response: &BudgetResetResponse,
        harness: &Harness,
    ) -> Result<Self, Box<HelperError>> {
        Ok(Self {
            status: 200_u16,
            detail: serde_json::to_value(response)?,
            effects: Effects::of(harness),
        })
    }

    // FastAPI renders HTTPException.detail unchanged; the request validator sends its issues.
    fn from_error(error: &ResetError, harness: Option<&Harness>) -> Self {
        let detail = match error {
            ResetError::RequestValidation { message } => validation_detail(message),
            ResetError::AccessDenied => json!(error.to_string()),
            ResetError::NoDatabase
            | ResetError::SelfReset
            | ResetError::NotAMember { .. }
            | ResetError::BadRequest { .. }
            | ResetError::SpendResetUnavailable
            | ResetError::TeamLookup(_)
            | ResetError::Access(_)
            | ResetError::Database { .. } => json!({ "error": error.to_string() }),
        };
        Self {
            status: error.status().unwrap_or(500_u16),
            detail,
            effects: harness.map_or_else(Effects::default, Effects::of),
        }
    }
}

// the issue FastAPI's RequestValidationError renders, with the body prefix
fn validation_detail(message: &str) -> JsonValue {
    if message.contains("missing field") {
        json!([{"type": "missing", "loc": ["body", "reset_to"], "msg": "Field required"}])
    } else if message.contains("not a boolean") {
        json!([{
            "type": "value_error",
            "loc": ["body", "reset_to"],
            "msg": format!("Value error, {message}"),
        }])
    } else {
        json!([{
            "type": "float_parsing",
            "loc": ["body", "reset_to"],
            "msg": "Input should be a valid number",
        }])
    }
}
