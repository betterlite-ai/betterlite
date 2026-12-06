use axum::http::StatusCode;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_models::decisions::Json;
use betterlite_server_base::management_guards::duration::validate_budget_duration;
use rust_decimal::Decimal;

use crate::key_policy_fields::model_budget::validate_model_max_budget;
use crate::member_request_contracts::MemberContractError;
use crate::member_request_contracts::organization::OrganizationUpdateRequestV2;
use crate::member_request_contracts::organization::PresentFields as _;

use super::error::PatchError;
use super::projection::{ALIAS_FIELD, MODELS_FIELD, PERMISSION_FIELD, permission_fields};
use super::state::OrganizationPatchState;

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Contract(#[from] MemberContractError),
}

pub fn decode_request(body: &[u8]) -> Result<OrganizationUpdateRequestV2, DecodeError> {
    match serde_json::from_slice::<Json>(body) {
        Ok(value) => Ok(OrganizationUpdateRequestV2::from_value(&value)?),
        Err(error) => Err(DecodeError::Json(error)),
    }
}

// LiteLLM's order: budgets, integer limits, duration, model budgets, clear tokens, empty permission
pub fn validate(
    state: &OrganizationPatchState,
    request: &OrganizationUpdateRequestV2,
) -> Result<(), PatchError> {
    validate_budget("max_budget", request.max_budget)?;
    validate_budget("soft_budget", request.soft_budget)?;
    for (field, value) in [
        ("tpm_limit", request.tpm_limit),
        ("rpm_limit", request.rpm_limit),
        ("max_parallel_requests", request.max_parallel_requests),
    ] {
        let Some(number) = value else {
            continue;
        };
        if number < 0 {
            return Err(PatchError::NonNegativeLimit {
                field,
                received: number,
            });
        }
    }
    validate_duration(state, request.budget_duration.as_deref())?;
    validate_model_max_budget(request.model_max_budget.as_ref())?;
    validate_clear_tokens(request)
}

// a Decimal is always finite; only a value below zero is rejected, and zero keeps its sign
fn validate_budget(field: &'static str, amount: Option<Decimal>) -> Result<(), PatchError> {
    let Some(value) = amount else {
        return Ok(());
    };
    if value < Decimal::ZERO {
        return Err(PatchError::NonFiniteBudget {
            field,
            received: value.to_string(),
        });
    }
    Ok(())
}

fn validate_duration(
    state: &OrganizationPatchState,
    duration: Option<&str>,
) -> Result<(), PatchError> {
    let now = state.clock.now();
    let clocks = ResetClocks {
        reset_now: now,
        calendar_now: now,
        calendar_timezone: None,
    };
    validate_budget_duration(
        duration,
        StatusCode::UNPROCESSABLE_ENTITY,
        &state.budget_reset,
        clocks,
        &state.timezone_database,
    )?;
    Ok(())
}

fn validate_clear_tokens(request: &OrganizationUpdateRequestV2) -> Result<(), PatchError> {
    let present = request.fields_set();
    if present.contains(ALIAS_FIELD) && request.organization_alias.is_none() {
        return Err(PatchError::AliasCleared);
    }
    if present.contains(MODELS_FIELD) && request.models.is_none() {
        return Err(PatchError::ModelsNull);
    }
    if present.contains(PERMISSION_FIELD) {
        let empty = match &request.object_permission {
            Some(base) => permission_fields(base)?.is_empty(),
            None => false,
        };
        if empty {
            return Err(PatchError::EmptyPermission);
        }
    }
    Ok(())
}
