use std::collections::BTreeSet;

use axum::http::StatusCode;
use betterlite_auth::auth_limit_inputs::batch::{
    BatchEnqueuedTokenLimitField, BatchLimitRequest, enforce_batch_admin_only,
};
use betterlite_auth::auth_limit_inputs::error::ManagementEntity;
use betterlite_auth::auth_limit_inputs::estimates::{
    OutputTokenEstimateField, OutputTokenEstimateRequest, enforce_estimate_admin_only,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::analytics::python::float_text;
use betterlite_server_base::management_guards::amounts::Amount as GuardAmount;
use betterlite_server_base::management_guards::duration::validate_budget_duration;
use betterlite_server_base::management_guards::team_budget::{
    ModelBudgetConfig, validate_team_model_max_budget,
};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;

use crate::team_request_contracts::create::NewTeamRequest;

use super::error::TeamCreateError;

const BUDGET_FIELDS: [(&str, fn(&NewTeamRequest) -> Option<GuardAmount>); 3] = [
    ("max_budget", |request| {
        request.team.max_budget.map(GuardAmount::Finite)
    }),
    ("team_member_budget", |request| {
        request
            .extra
            .team_member_budget
            .map(|amount| GuardAmount::Finite(amount.0))
    }),
    ("soft_budget", |request| {
        request.team.soft_budget.map(GuardAmount::Finite)
    }),
];

// the three request money values, each refused with Python's float text of the value
pub fn check_budget_amounts(request: &NewTeamRequest) -> Result<(), TeamCreateError> {
    for (field, read) in BUDGET_FIELDS {
        validate_budget_amount(field, read(request))?;
    }
    Ok(())
}

pub fn validate_budget_amount(
    field: &'static str,
    amount: Option<GuardAmount>,
) -> Result<(), TeamCreateError> {
    let negative = matches!(
        &amount,
        Some(GuardAmount::Finite(value)) if *value < Decimal::ZERO
    );
    let non_finite = !matches!(&amount, Some(GuardAmount::Finite(_)) | None);
    if negative || non_finite {
        return Err(TeamCreateError::Http {
            status: 400,
            message: format!(
                "{field} must be a non-negative finite number. Received: {}",
                amount_text(amount)
            ),
        });
    }
    Ok(())
}

// Python str(float), including nan and inf, which never reach Decimal
fn amount_text(amount: Option<GuardAmount>) -> String {
    match amount {
        Some(GuardAmount::Finite(value)) => float_text(value.to_f64().unwrap_or_default()),
        Some(GuardAmount::Nan) => float_text(f64::NAN),
        Some(GuardAmount::PositiveInfinity) => float_text(f64::INFINITY),
        Some(GuardAmount::NegativeInfinity) => float_text(f64::NEG_INFINITY),
        None => String::from("None"),
    }
}

// validate_budget_duration runs for the team, then the member budget; both answer 400
pub fn check_budget_guards(
    request: &NewTeamRequest,
    settings: &BudgetResetSettings,
    clocks: ResetClocks<'_>,
    database: &TimeZoneDatabase,
) -> Result<(), TeamCreateError> {
    validate_budget_duration(
        request.team.budget_duration.as_deref(),
        StatusCode::BAD_REQUEST,
        settings,
        clocks,
        database,
    )?;
    validate_budget_duration(
        request.extra.team_member_budget_duration.as_deref(),
        StatusCode::BAD_REQUEST,
        settings,
        clocks,
        database,
    )?;
    let configs = request.extra.model_max_budget.as_ref().map(|budgets| {
        budgets
            .iter()
            .map(|(model, config)| {
                (
                    model.clone(),
                    ModelBudgetConfig {
                        max_budget: config
                            .max_budget
                            .map(|amount| GuardAmount::Finite(amount.0)),
                        budget_duration: config.budget_duration.as_deref(),
                        tpm_limit: config.tpm_limit,
                        rpm_limit: config.rpm_limit,
                    },
                )
            })
            .collect()
    });
    validate_team_model_max_budget(configs.as_ref(), settings, clocks, database)?;
    Ok(())
}

// soft_budget >= max_budget is refused only when the caller sent max_budget explicitly
pub fn check_soft_budget(request: &NewTeamRequest) -> Result<(), TeamCreateError> {
    let (Some(soft), Some(maximum)) = (request.team.soft_budget, request.team.max_budget) else {
        return Ok(());
    };
    if soft < maximum {
        return Ok(());
    }
    Err(TeamCreateError::Http {
        status: 400,
        message: format!(
            "soft_budget ({}) must be strictly lower than max_budget ({})",
            float_text(soft.to_f64().unwrap_or_default()),
            float_text(maximum.to_f64().unwrap_or_default())
        ),
    })
}

// enforce_output_token_estimates_are_admin_only and enforce_batch_enqueued_token_limit_is_admin_only
pub fn check_admin_only(
    request: &NewTeamRequest,
    caller: &UserAPIKeyAuth,
) -> Result<(), TeamCreateError> {
    enforce_estimates(request, caller)?;
    enforce_batch_limit(request, caller)
}

fn enforce_estimates(
    request: &NewTeamRequest,
    caller: &UserAPIKeyAuth,
) -> Result<(), TeamCreateError> {
    let estimate_fields = estimate_fields(request);
    let per_model = request
        .extra
        .per_model_output_tokens
        .as_ref()
        .map(|estimates| {
            estimates
                .iter()
                .map(|(model, estimate)| (model.clone(), estimate.0))
                .collect()
        });
    enforce_estimate_admin_only(
        &OutputTokenEstimateRequest {
            metadata: request.team.metadata.as_ref(),
            estimate: request
                .extra
                .estimated_output_tokens
                .as_ref()
                .map(|value| value.0),
            estimate_per_model: per_model.as_ref(),
            model_fields_set: &estimate_fields,
        },
        None,
        caller,
        ManagementEntity::Team,
    )?;
    Ok(())
}

fn estimate_fields(request: &NewTeamRequest) -> BTreeSet<OutputTokenEstimateField> {
    let mut set = BTreeSet::new();
    if matches!(&request.raw, JsonData::Object(fields) if fields.contains_key("metadata")) {
        set.insert(OutputTokenEstimateField::Metadata);
    }
    if matches!(
        &request.raw,
        JsonData::Object(fields) if fields.contains_key("default_estimated_output_tokens")
    ) {
        set.insert(OutputTokenEstimateField::Estimate);
    }
    if matches!(
        &request.raw,
        JsonData::Object(fields) if fields.contains_key("default_estimated_output_tokens_per_model")
    ) {
        set.insert(OutputTokenEstimateField::EstimatePerModel);
    }
    set
}

fn enforce_batch_limit(
    request: &NewTeamRequest,
    caller: &UserAPIKeyAuth,
) -> Result<(), TeamCreateError> {
    let mut batch_fields = BTreeSet::new();
    if matches!(&request.raw, JsonData::Object(fields) if fields.contains_key("metadata")) {
        batch_fields.insert(BatchEnqueuedTokenLimitField::Metadata);
    }
    enforce_batch_admin_only(
        &BatchLimitRequest {
            metadata: request.team.metadata.as_ref(),
            model_fields_set: &batch_fields,
        },
        None,
        caller,
        ManagementEntity::Team,
    )?;
    Ok(())
}
