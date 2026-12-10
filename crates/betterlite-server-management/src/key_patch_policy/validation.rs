use std::collections::BTreeSet;

use axum::http::StatusCode;
use betterlite_auth::auth_end_users::defaults::key_end_user_budget_id;
use betterlite_auth::auth_limit_inputs::batch::{
    BatchEnqueuedTokenLimitField, BatchLimitRequest, enforce_batch_admin_only,
};
use betterlite_auth::auth_limit_inputs::error::ManagementEntity;
use betterlite_auth::auth_limit_inputs::estimates::{
    OutputTokenEstimateField, OutputTokenEstimateRequest, enforce_estimate_admin_only,
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_base::management_guards::amounts::{
    Amount as GuardAmount, validate_finite_spend,
};
use betterlite_server_base::management_guards::caller::{
    check_guardrail_opt_out, check_passthrough_routes,
};
use betterlite_server_base::management_guards::duration::validate_budget_duration;
use secrecy::ExposeSecret as _;

use super::acting_admin::acting_as_team_admin_for_key_update;
use super::deps::PatchDeps;
use super::errors::{http_error, http_text, limit_inputs_failure};
use super::object_permission::validate_mcp_servers_for_key_update;
use crate::key_delegation::ownership::validate_ownership_change;
use crate::key_delegation::permissions::check_permissions_access;
use crate::key_delegation::request::KeyDelegationRequest;
use crate::key_delegation::routes::enforce_routes_update;
use crate::key_limit_policy::request::KeyLimitRequest;
use crate::key_management::error::CaughtFailure;
use crate::key_patch_fields::accessors::{
    is_different_team, requested_end_user_budget_id, require_prisma_client,
};

// _validate_update_key_data: the ordered policy run, each failure stopping every later read.
pub async fn validate_update_key_data(
    data: &mut UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
) -> Result<(), CaughtFailure> {
    require_prisma_client(deps.client)?;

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
    )?;

    let is_proxy_admin = deps.caller.is_proxy_admin();
    let team_caller = deps.caller.team_caller();
    let delegation_caller = deps.caller.delegation_caller(false);
    let delegation = KeyDelegationRequest::from(&data.base);
    enforce_routes_update(
        &delegation.allowed_routes,
        existing.allowed_routes.0.as_deref(),
        delegation_caller,
    )?;

    let metadata_payload = data.update.metadata.as_ref().and_then(Option::as_ref);
    let metadata_json = metadata_payload.map(|payload| JsonData::Object(payload.0.clone()));
    let existing_metadata_json = JsonData::Object(existing.metadata.0.clone());
    let passthrough = data
        .base
        .key_fields
        .allowed_passthrough_routes
        .as_ref()
        .and_then(Option::as_ref)
        .map(Vec::as_slice);
    check_passthrough_routes(deps.principal, passthrough, metadata_json.as_ref(), "key")?;
    check_permissions_access(&delegation.permissions, delegation_caller)?;
    let disable_guardrails = data
        .base
        .key_fields
        .disable_global_guardrails
        .as_ref()
        .and_then(Option::as_ref)
        .copied();
    check_guardrail_opt_out(
        deps.principal,
        disable_guardrails,
        metadata_json.as_ref(),
        Some(&existing_metadata_json),
        "key",
    )?;
    validate_ownership_change(
        Some(&delegation),
        existing.user_id.as_deref(),
        delegation_caller,
    )?;

    let request_team = data.base.base.team_id.as_ref().and_then(Option::as_ref);
    let request_project = data.update.project_id.as_ref().and_then(Option::as_ref);
    let project_supplied = data.update.project_id.is_some();
    if let Some(project_id) = request_project
        && Some(project_id) != existing.project_id.as_deref()
    {
        return Err(http_text(
            400,
            String::from("Project reassignment is not supported. Use null to detach the key."),
        ));
    }
    let is_project_change = project_supplied && request_project != existing.project_id.as_deref();

    let acting_as_team_admin = acting_as_team_admin_for_key_update(data, existing, deps).await?;
    let access_owner = if acting_as_team_admin {
        deps.caller.user_id.as_deref()
    } else {
        existing.user_id.as_deref()
    };
    deps.checks
        .common_access(&team_caller, &data.base, access_owner)
        .await?;
    deps.checks
        .team_route(&team_caller, existing.team_id.as_deref())
        .await?;

    let request_max_budget = data
        .base
        .base
        .max_budget
        .as_ref()
        .and_then(Option::as_ref)
        .map(|amount| amount.0);
    let max_budget_changed =
        request_max_budget.is_some_and(|value| Some(value) != existing.max_budget);
    let spend_supplied = data
        .update
        .spend
        .as_ref()
        .and_then(Option::as_ref)
        .is_some();
    let budget_change = max_budget_changed
        || spend_supplied
        || data.base.base.budget_limits.is_some()
        || data.update.soft_budget.is_some();

    let throttle_requested = data
        .base
        .key_fields
        .throttle_on_budget_exceeded
        .as_ref()
        .and_then(Option::as_ref)
        == Some(&true);
    let existing_throttle =
        existing.metadata.0.get("throttle_on_budget_exceeded") == Some(&JsonData::Bool(true));
    if throttle_requested && !existing_throttle && !is_proxy_admin {
        return Err(http_error(
            403,
            String::from("Only proxy admins can enable throttle_on_budget_exceeded on a key."),
        ));
    }

    let requested_budget = requested_end_user_budget_id(&data.base);
    let existing_budget = key_end_user_budget_id(Some(&existing.metadata));
    deps.checks
        .end_user_budget(requested_budget.as_deref(), existing_budget, &team_caller)
        .await?;

    let mut estimate_fields = BTreeSet::new();
    if data.update.metadata.is_some() {
        estimate_fields.insert(OutputTokenEstimateField::Metadata);
    }
    if data.base.key_fields.estimated_output_tokens.is_some() {
        estimate_fields.insert(OutputTokenEstimateField::Estimate);
    }
    if data.base.key_fields.per_model_output_tokens.is_some() {
        estimate_fields.insert(OutputTokenEstimateField::EstimatePerModel);
    }
    let estimate_request = OutputTokenEstimateRequest {
        metadata: metadata_payload.map(|payload| &payload.0),
        estimate: data
            .base
            .key_fields
            .estimated_output_tokens
            .as_ref()
            .and_then(Option::as_ref)
            .copied(),
        estimate_per_model: data
            .base
            .key_fields
            .per_model_output_tokens
            .as_ref()
            .and_then(Option::as_ref),
        model_fields_set: &estimate_fields,
    };
    enforce_estimate_admin_only(
        &estimate_request,
        Some(&existing.metadata.0),
        deps.auth,
        ManagementEntity::Key,
    )
    .map_err(|error| limit_inputs_failure(&error))?;

    let mut batch_fields = BTreeSet::new();
    if data.update.metadata.is_some() {
        batch_fields.insert(BatchEnqueuedTokenLimitField::Metadata);
    }
    let batch_request = BatchLimitRequest {
        metadata: metadata_payload.map(|payload| &payload.0),
        model_fields_set: &batch_fields,
    };
    enforce_batch_admin_only(
        &batch_request,
        Some(&existing.metadata.0),
        deps.auth,
        ManagementEntity::Key,
    )
    .map_err(|error| limit_inputs_failure(&error))?;

    let caller_is_creator = deps.caller.user_id.as_deref().is_some_and(|caller_id| {
        existing.created_by.as_deref() == Some(caller_id)
            && existing.user_id.as_deref() == Some(caller_id)
    });
    let can_skip_admin_check =
        (caller_is_creator || existing.team_id.is_some()) && !(budget_change || is_project_change);
    if !is_proxy_admin && !can_skip_admin_check {
        let route = if budget_change {
            "/key/update (max_budget/spend)"
        } else {
            "/key/update"
        };
        let hashed_token = existing
            .token
            .as_ref()
            .map(|token| token.expose_secret().as_str());
        deps.checks
            .key_admin_access(deps.caller, &team_caller, hashed_token, route)
            .await?;
    }

    let team_id_to_check = request_team.or(existing.team_id.as_deref());
    let mut team_obj: Option<LiteLLMTeamTableCachedObj> = None;
    if let Some(team_id) = team_id_to_check {
        let found = deps.checks.fresh_team(team_id).await?;
        if found.is_none()
            && let Some(requested_team) = request_team
            && !is_proxy_admin
        {
            return Err(http_text(
                400,
                format!(
                    "Team not found for team_id={requested_team}. Non-admin users cannot set keys to non-existent teams."
                ),
            ));
        }
        if let Some(team) = found.as_ref() {
            let limits = KeyLimitRequest::from(&*data);
            deps.checks.team_key_limits(team, &limits).await?;
        }
        team_obj = found;
    }

    let access_group_ids = data
        .base
        .key_fields
        .access_group_ids
        .as_ref()
        .and_then(Option::as_ref)
        .map(Vec::as_slice);
    deps.checks
        .access_groups(&team_caller, team_obj.as_ref(), access_group_ids)?;

    let project_to_check = if project_supplied {
        request_project
    } else {
        existing.project_id.as_deref()
    };
    if let Some(project_id) = project_to_check {
        let models_supplied = data
            .base
            .base
            .models
            .as_ref()
            .and_then(Option::as_ref)
            .is_some();
        if models_supplied || request_max_budget.is_some() {
            let limits = KeyLimitRequest::from(&*data);
            deps.checks.project_key_limits(project_id, &limits).await?;
        }
    }

    let request_org = data
        .update
        .organization_id
        .as_ref()
        .and_then(Option::as_ref);
    let existing_org_id: Option<&str> = None;
    if let Some(organization_id) = request_org
        && Some(organization_id) != existing_org_id
        && !is_proxy_admin
    {
        deps.checks
            .org_assignment(deps.caller.user_id.as_deref(), organization_id)
            .await?;
    }
    let throughput_changed = request_org.is_some()
        || data
            .base
            .base
            .tpm_limit
            .as_ref()
            .and_then(Option::as_ref)
            .is_some()
        || data
            .base
            .base
            .rpm_limit
            .as_ref()
            .and_then(Option::as_ref)
            .is_some()
        || data
            .base
            .key_fields
            .tpm_limit_type
            .as_ref()
            .and_then(Option::as_ref)
            .is_some()
        || data
            .base
            .key_fields
            .rpm_limit_type
            .as_ref()
            .and_then(Option::as_ref)
            .is_some();
    if let Some(organization_id) = request_org.or(existing_org_id)
        && throughput_changed
    {
        let Some(organization) = deps.checks.fresh_org(organization_id).await? else {
            return Err(http_text(
                400,
                format!("Organization not found for organization_id={organization_id}"),
            ));
        };
        let limits = KeyLimitRequest::from(&*data);
        deps.checks.org_key_limits(&organization, &limits).await?;
    }

    if is_different_team(request_team, existing.team_id.as_deref()) {
        if !deps.llm_router_present {
            return Err(http_error(
                400,
                String::from(
                    "LLM router not found. Please set it up by passing in a valid config.yaml or adding models via the UI.",
                ),
            ));
        }
        let Some(team) = team_obj.as_ref() else {
            return Err(http_error(
                500,
                String::from("Team object not found for team change validation"),
            ));
        };
        deps.checks
            .team_change(existing, &team.team, &team_caller)
            .await?;
    }

    if data.base.object_permission().is_some() {
        let normalized = validate_mcp_servers_for_key_update(
            data,
            team_obj.as_ref(),
            existing,
            deps,
            is_proxy_admin,
        )
        .await?;
        if let Some(permission) = normalized {
            data.base.base.object_permission = Some(Some(permission));
        }
    }
    Ok(())
}
