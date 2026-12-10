use axum::http::StatusCode;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_base::management_guards::amounts::{
    Amount as GuardAmount, validate_finite_spend,
};
use betterlite_server_base::management_guards::caller::{
    check_guardrail_opt_out, check_passthrough_routes,
};
use betterlite_server_base::management_guards::duration::validate_budget_duration;

mod checks;
mod limits;

use self::checks::{
    budget_change_requested, validate_end_user_budget, validate_key_admin_access,
    validate_limit_input_guards, validate_throttle,
};
use super::acting_admin::acting_team_admin;
use super::deps::PatchDeps;
use super::errors::http_text;
use crate::key_delegation::ownership::validate_ownership_change;
use crate::key_delegation::permissions::check_permissions_access;
use crate::key_delegation::request::KeyDelegationRequest;
use crate::key_delegation::routes::enforce_routes_update;
use crate::key_management::error::CaughtFailure;
use crate::key_patch_fields::accessors::require_prisma_client;

// The two request changes that stop the creator and team-key shortcuts from skipping the admin check.
struct KeyChange {
    is_budget_change: bool,
    is_project_change: bool,
}

// _validate_update_key_data: the ordered policy run, each failure stopping every later read.
pub async fn validate_update_key_data(
    data: &mut UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
) -> Result<(), CaughtFailure> {
    require_prisma_client(deps.client)?;
    validate_request_values(data, deps)?;
    validate_delegation_guards(data, existing, deps)?;
    let is_project_change = validate_project_change(data, existing)?;
    check_acting_admin(data, existing, deps).await?;
    let is_budget_change = budget_change_requested(data, existing);
    validate_throttle(data, existing, deps)?;
    let team_caller = deps.caller.team_caller();
    validate_end_user_budget(data, existing, deps, &team_caller).await?;
    validate_limit_input_guards(data, existing, deps)?;
    let is_proxy_admin = deps.caller.is_proxy_admin();
    let change = KeyChange {
        is_budget_change,
        is_project_change,
    };
    validate_key_admin_access(existing, deps, &team_caller, is_proxy_admin, change).await?;
    limits::check_limits(data, existing, deps, &team_caller, is_proxy_admin).await?;
    Ok(())
}

fn validate_request_values(
    data: &UpdateKeyRequest,
    deps: &PatchDeps<'_>,
) -> Result<(), CaughtFailure> {
    let spend = data
        .update
        .spend
        .as_ref()
        .and_then(Option::as_ref)
        .map(|amount| GuardAmount::Finite(amount.0));
    validate_finite_spend(spend)?;
    let duration = data
        .base
        .base
        .budget_duration
        .as_ref()
        .and_then(Option::as_deref);
    validate_budget_duration(
        duration,
        StatusCode::BAD_REQUEST,
        deps.reset,
        deps.clocks,
        deps.timezones,
    )
}

// The request's metadata and the stored row's, as the JSON the guards compare.
fn metadata_views(
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
) -> (Option<JsonData>, JsonData) {
    let stored = JsonData::Object(existing.metadata.0.clone());
    let payload = data.update.metadata.as_ref().and_then(Option::as_ref);
    let requested = payload.map(|value| JsonData::Object(value.0.clone()));
    (requested, stored)
}

fn validate_delegation_guards(
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
) -> Result<(), CaughtFailure> {
    let delegation = KeyDelegationRequest::from(&data.base);
    let caller = deps.caller.delegation_caller(false);
    enforce_routes_update(
        &delegation.allowed_routes,
        existing.allowed_routes.0.as_deref(),
        caller,
    )?;
    let (requested, stored) = metadata_views(data, existing);
    let passthrough = data
        .base
        .key_fields
        .allowed_passthrough_routes
        .as_ref()
        .and_then(Option::as_ref)
        .map(Vec::as_slice);
    check_passthrough_routes(deps.principal, passthrough, requested.as_ref(), "key")?;
    check_permissions_access(&delegation.permissions, caller)?;
    let disabled = data
        .base
        .key_fields
        .disable_global_guardrails
        .as_ref()
        .and_then(Option::as_ref)
        .copied();
    check_guardrail_opt_out(
        deps.principal,
        disabled,
        requested.as_ref(),
        Some(&stored),
        "key",
    )?;
    validate_ownership_change(Some(&delegation), existing.user_id.as_deref(), caller)
}

fn validate_project_change(
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
) -> Result<bool, CaughtFailure> {
    let project = data
        .update
        .project_id
        .as_ref()
        .and_then(Option::as_ref)
        .map(String::as_str);
    if let Some(project_id) = project
        && Some(project_id) != existing.project_id.as_deref()
    {
        return Err(http_text(
            400,
            String::from("Project reassignment is not supported. Use null to detach the key."),
        ));
    }
    let supplied = data.update.project_id.is_some();
    Ok(supplied && project != existing.project_id.as_deref())
}

async fn check_acting_admin(
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
) -> Result<(), CaughtFailure> {
    let acting_as_team_admin = acting_team_admin(data, existing, deps).await?;
    let access_owner = if acting_as_team_admin {
        deps.caller.user_id.as_deref()
    } else {
        existing.user_id.as_deref()
    };
    let team_caller = deps.caller.team_caller();
    deps.checks
        .common_access(&team_caller, &data.base, access_owner)
        .await?;
    deps.checks
        .team_route(&team_caller, existing.team_id.as_deref())
        .await
}
