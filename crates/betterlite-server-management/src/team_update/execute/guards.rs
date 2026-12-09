use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::auth_limit_inputs::batch::{
    BatchEnqueuedTokenLimitField, BatchLimitRequest, enforce_batch_admin_only,
};
use betterlite_auth::auth_limit_inputs::error::ManagementEntity;
use betterlite_auth::auth_limit_inputs::estimates::{
    OutputTokenEstimateField, OutputTokenEstimateRequest, enforce_estimate_admin_only,
};
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::team_admin_fields::{
    EDITABLE_FIELDS_SETTING, SUPPORTED_TEAM_FIELDS, resolve_editable_fields,
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_base::management_guards::caller::{
    check_guardrail_opt_out, check_passthrough_routes,
};
use betterlite_server_base::team_access::access::TeamRole;
use betterlite_server_base::team_access::caller::TeamCaller;

use super::super::effects::TeamUpdateEffects;
use super::super::error::TeamUpdateError;
use super::{TeamUpdateCaller, TeamUpdateSession, TeamUpdateSettings};
use crate::team_admin_fields::team::{edit_verdict, request_or_raise};
use crate::team_limits::defaults::Caller as LimitsCaller;
use crate::team_limits::guard::{MaxBudgetGuard, budget_update_authority};
use crate::team_request_contracts::shared::RequestProjection as _;
use crate::team_request_contracts::update::UpdateTeamRequest;

pub(super) fn filter_for_team_admin(
    request: UpdateTeamRequest,
    existing: &LiteLLMTeamTable,
    role: TeamRole,
    settings: &TeamUpdateSettings<'_>,
) -> Result<UpdateTeamRequest, TeamUpdateError> {
    if role != TeamRole::TeamAdmin {
        return Ok(request);
    }
    let permitted = resolve_editable_fields(
        settings.general.entries.get(EDITABLE_FIELDS_SETTING),
        &SUPPORTED_TEAM_FIELDS,
    )
    .fields;
    let verdict = edit_verdict(&request, existing, &permitted)?;
    Ok(request_or_raise(verdict)?)
}

pub(super) async fn check_router_settings(
    request: &UpdateTeamRequest,
    effects: &dyn TeamUpdateEffects,
) -> Result<(), TeamUpdateError> {
    let Some(router_settings) = request.fields.router_settings.as_ref() else {
        return Ok(());
    };
    effects
        .validate_router_weights(router_settings, &request.team_id)
        .await
}

pub(super) fn check_admin_only_grants(
    request: &UpdateTeamRequest,
    existing: &LiteLLMTeamTable,
    caller: &TeamUpdateCaller<'_>,
) -> Result<(), TeamUpdateError> {
    let stored = existing.fields.base.metadata.as_ref();
    let sent = request.fields.metadata.as_ref();
    check_output_estimates(request, sent, stored, caller)?;
    check_batch_limits(request, sent, stored, caller)?;
    check_metadata_grants(request, existing, caller)
}

fn check_output_estimates(
    request: &UpdateTeamRequest,
    sent: Option<&BTreeMap<String, JsonData>>,
    stored: Option<&BTreeMap<String, JsonData>>,
    caller: &TeamUpdateCaller<'_>,
) -> Result<(), TeamUpdateError> {
    let per_model: Option<BTreeMap<String, i64>> = request
        .fields
        .per_model_output_tokens
        .as_ref()
        .map(|estimates| {
            estimates
                .iter()
                .map(|(model, estimate)| (model.clone(), estimate.0))
                .collect()
        });
    let fields_set = estimate_fields_set(request);
    enforce_estimate_admin_only(
        &OutputTokenEstimateRequest {
            metadata: sent,
            estimate: request
                .fields
                .estimated_output_tokens
                .as_ref()
                .map(|value| value.0),
            estimate_per_model: per_model.as_ref(),
            model_fields_set: &fields_set,
        },
        stored,
        caller.auth,
        ManagementEntity::Team,
    )?;
    Ok(())
}

fn check_batch_limits(
    request: &UpdateTeamRequest,
    sent: Option<&BTreeMap<String, JsonData>>,
    stored: Option<&BTreeMap<String, JsonData>>,
    caller: &TeamUpdateCaller<'_>,
) -> Result<(), TeamUpdateError> {
    let mut batch_fields = BTreeSet::new();
    if submitted(request, "metadata") {
        batch_fields.insert(BatchEnqueuedTokenLimitField::Metadata);
    }
    enforce_batch_admin_only(
        &BatchLimitRequest {
            metadata: sent,
            model_fields_set: &batch_fields,
        },
        stored,
        caller.auth,
        ManagementEntity::Team,
    )?;
    Ok(())
}

fn check_metadata_grants(
    request: &UpdateTeamRequest,
    existing: &LiteLLMTeamTable,
    caller: &TeamUpdateCaller<'_>,
) -> Result<(), TeamUpdateError> {
    let sent_document = request
        .fields
        .metadata
        .as_ref()
        .map(|fields| JsonData::Object(fields.clone()));
    let stored_document = existing
        .fields
        .base
        .metadata
        .as_ref()
        .map(|fields| JsonData::Object(fields.clone()));
    check_passthrough_routes(
        caller.principal,
        request.fields.allowed_passthrough_routes.as_deref(),
        sent_document.as_ref(),
        "team",
    )?;
    check_guardrail_opt_out(
        caller.principal,
        request.fields.disable_global_guardrails,
        sent_document.as_ref(),
        stored_document.as_ref(),
        "team",
    )?;
    Ok(())
}

fn submitted(request: &UpdateTeamRequest, field: &str) -> bool {
    match request.supplied_document() {
        JsonData::Object(fields) => fields.contains_key(field),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_) => false,
    }
}

fn estimate_fields_set(request: &UpdateTeamRequest) -> BTreeSet<OutputTokenEstimateField> {
    let mut fields_set = BTreeSet::new();
    if submitted(request, "metadata") {
        fields_set.insert(OutputTokenEstimateField::Metadata);
    }
    if submitted(request, "default_estimated_output_tokens") {
        fields_set.insert(OutputTokenEstimateField::Estimate);
    }
    if submitted(request, "default_estimated_output_tokens_per_model") {
        fields_set.insert(OutputTokenEstimateField::EstimatePerModel);
    }
    fields_set
}

pub(super) async fn apply_organization_change(
    request: &mut UpdateTeamRequest,
    existing: &LiteLLMTeamTable,
    caller: &TeamCaller,
    effects: &dyn TeamUpdateEffects,
) -> Result<(), TeamUpdateError> {
    let Some(organization_id) = request.fields.organization_id.clone() else {
        return Ok(());
    };
    if organization_id.is_empty() {
        request.fields.organization_id = None;
        return Ok(());
    }
    let current = existing.fields.base.organization_id.as_deref();
    if current != Some(organization_id.as_str()) && caller.user_role != Some(UserRole::ProxyAdmin) {
        let allowed = match caller.user_id.as_deref().filter(|id| !id.is_empty()) {
            Some(user_id) => {
                effects
                    .destination_org_admin(user_id, &organization_id)
                    .await?
            }
            None => false,
        };
        if !allowed {
            return Err(TeamUpdateError::http(
                403,
                "Relocating a team to a different organization requires PROXY_ADMIN or org-admin of the destination org.",
            ));
        }
    }
    effects
        .validate_organization_move(&organization_id, existing, caller.user_role)
        .await
}

pub(super) async fn check_organization_limits(
    request: &UpdateTeamRequest,
    existing: &LiteLLMTeamTable,
    effects: &dyn TeamUpdateEffects,
) -> Result<(), TeamUpdateError> {
    let organization_id = request
        .fields
        .organization_id
        .clone()
        .or_else(|| existing.fields.base.organization_id.clone());
    let Some(organization_id) = organization_id else {
        return Ok(());
    };
    effects.check_org_limits(&organization_id, request).await
}

pub(super) fn budget_guard(
    request: &UpdateTeamRequest,
    existing: &LiteLLMTeamTable,
    role: TeamRole,
    caller: &TeamCaller,
) -> Result<Option<MaxBudgetGuard>, TeamUpdateError> {
    let in_organization =
        request.fields.organization_id.is_some() || existing.fields.base.organization_id.is_some();
    if in_organization && role != TeamRole::TeamAdmin {
        return Ok(None);
    }
    let limits_caller = LimitsCaller {
        user_id: caller.user_id.clone(),
        user_role: caller.user_role,
    };
    Ok(budget_update_authority(
        request,
        &limits_caller,
        existing.fields.base.max_budget.map(Amount),
    )?)
}

pub(super) async fn check_model_budget_authority(
    request: &UpdateTeamRequest,
    existing: &LiteLLMTeamTable,
    caller: &TeamCaller,
    session: TeamUpdateSession<'_>,
) -> Result<(), TeamUpdateError> {
    session
        .effects
        .validate_model_budget_authority(
            request,
            existing.fields.model_max_budget.0.as_ref(),
            caller,
        )
        .await
}
