use std::collections::BTreeMap;

use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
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
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::runtime::Builder;

mod effects;

use self::effects::Effects;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    endpoint: Endpoint,
    #[serde(default = "default_database")]
    database: bool,
    #[serde(default = "default_allowed")]
    allowed: bool,
    caller: CallerSeed,
    team_id: String,
    user_id: String,
    team: TeamSeed,
    #[serde(default)]
    membership: Option<MembershipSeed>,
    #[serde(default)]
    budgets: Vec<String>,
    #[serde(default)]
    body: JsonValue,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Endpoint {
    Spend,
    Budget,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CallerSeed {
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    user_role: Option<Role>,
}

// the LitellmUserRoles spellings the reset compares the caller against
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum Role {
    ProxyAdmin,
    OrgAdmin,
    InternalUser,
}

impl Role {
    const fn user_role(self) -> UserRole {
        match self {
            Self::ProxyAdmin => UserRole::ProxyAdmin,
            Self::OrgAdmin => UserRole::OrgAdmin,
            Self::InternalUser => UserRole::InternalUser,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TeamSeed {
    #[serde(default)]
    member_budget_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MembershipSeed {
    #[serde(default)]
    spend: Option<Decimal>,
    #[serde(default)]
    budget_id: Option<String>,
    #[serde(default)]
    max_budget: Option<Decimal>,
}

const fn default_database() -> bool {
    true
}

const fn default_allowed() -> bool {
    true
}

// The handler's response, its detail and the effects LiteLLM's collaborators received.
#[derive(Debug, Serialize)]
struct Answer {
    status: u16,
    detail: JsonValue,
    #[serde(flatten)]
    effects: Effects,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let answer = runtime.block_on(answer(input))?;
        Ok(serde_json::to_value(answer)?)
    }
}

async fn answer(input: &Input) -> Result<Answer, Box<HelperError>> {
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
