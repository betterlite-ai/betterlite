use axum::http::StatusCode;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_server_base::key_fields::values::Amount as ContractAmount;
use betterlite_server_base::management_guards::amounts::Amount as LimitAmount;
use betterlite_server_base::management_guards::duration::validate_budget_duration;
use betterlite_server_management::key_patch_fields::error::KeyPatchError;
use betterlite_server_management::key_patch_fields::soft_budget::{
    MAX_BUDGET, SOFT_BUDGET, validate_budget,
};

use crate::budget_api::error::BudgetApiError;
use crate::budget_api::values::BudgetResetClock;

// The typed validation boundary: a caller that bypasses HTTP JSON decoding can still hand in a non-finite amount.
pub fn validate_amounts(
    max_budget: Option<LimitAmount>,
    soft_budget: Option<LimitAmount>,
) -> Result<(), BudgetApiError> {
    validate_budget(MAX_BUDGET, max_budget).map_err(|error| amount_rejection(&error))?;
    validate_budget(SOFT_BUDGET, soft_budget).map_err(|error| amount_rejection(&error))
}

fn amount_rejection(error: &KeyPatchError) -> BudgetApiError {
    BudgetApiError::BadRequest {
        detail: error.to_string(),
    }
}

// The contract's Decimal amounts are always finite, so they enter the same boundary as a finite amount.
pub fn validate_contract_amounts(
    max_budget: Option<ContractAmount>,
    soft_budget: Option<ContractAmount>,
) -> Result<(), BudgetApiError> {
    let max = max_budget.map(|amount| LimitAmount::Finite(amount.0));
    let soft = soft_budget.map(|amount| LimitAmount::Finite(amount.0));
    validate_amounts(max, soft)
}

pub fn validate_duration(
    duration: Option<&str>,
    clock: &BudgetResetClock<'_>,
) -> Result<(), BudgetApiError> {
    let clocks = ResetClocks {
        reset_now: clock.now,
        calendar_now: clock.now,
        calendar_timezone: None,
    };
    validate_budget_duration(
        duration,
        StatusCode::BAD_REQUEST,
        clock.settings,
        clocks,
        clock.database,
    )
    .map_err(|error| BudgetApiError::BadRequest {
        detail: error.to_string(),
    })
}
