use std::collections::BTreeSet;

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
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_base::team_access::caller::TeamCaller;
use secrecy::ExposeSecret as _;

use super::super::deps::PatchDeps;
use super::super::errors::limit_inputs_failure;
use super::KeyChange;
use crate::key_management::error::CaughtFailure;
use crate::key_patch_fields::accessors::requested_end_user_budget_id;
use crate::key_regenerate::error::http_error;

pub(super) fn budget_change_requested(
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
) -> bool {
    let max_budget = data
        .base
        .base
        .max_budget
        .as_ref()
        .and_then(Option::as_ref)
        .map(|amount| amount.0);
    let max_budget_changed = max_budget.is_some_and(|value| Some(value) != existing.max_budget);
    let spend_supplied = data
        .update
        .spend
        .as_ref()
        .and_then(Option::as_ref)
        .is_some();
    max_budget_changed
        || spend_supplied
        || data.base.base.budget_limits.is_some()
        || data.update.soft_budget.is_some()
}

pub(super) fn validate_throttle(
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
) -> Result<(), CaughtFailure> {
    let enabling = data
        .base
        .key_fields
        .throttle_on_budget_exceeded
        .as_ref()
        .and_then(Option::as_ref)
        == Some(&true);
    if !enabling {
        return Ok(());
    }
    let stored =
        existing.metadata.0.get("throttle_on_budget_exceeded") == Some(&JsonData::Bool(true));
    if stored || deps.caller.is_proxy_admin() {
        return Ok(());
    }
    Err(http_error(
        403,
        String::from("Only proxy admins can enable throttle_on_budget_exceeded on a key."),
    ))
}

pub(super) async fn validate_end_user_budget(
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
    team_caller: &TeamCaller,
) -> Result<(), CaughtFailure> {
    let requested = requested_end_user_budget_id(&data.base);
    let stored = key_end_user_budget_id(Some(&existing.metadata));
    deps.checks
        .end_user_budget(requested.as_deref(), stored, team_caller)
        .await
}

fn estimate_fields(data: &UpdateKeyRequest) -> BTreeSet<OutputTokenEstimateField> {
    let mut fields = BTreeSet::new();
    if data.update.metadata.is_some() {
        fields.insert(OutputTokenEstimateField::Metadata);
    }
    if data.base.key_fields.estimated_output_tokens.is_some() {
        fields.insert(OutputTokenEstimateField::Estimate);
    }
    if data.base.key_fields.per_model_output_tokens.is_some() {
        fields.insert(OutputTokenEstimateField::EstimatePerModel);
    }
    fields
}

// The output-token estimate gate, then the batch token limit gate; a request without a metadata
// member leaves the stored batch limit untouched, so that gate has nothing to compare.
pub(super) fn validate_limit_input_guards(
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
) -> Result<(), CaughtFailure> {
    let stored = Some(&existing.metadata.0);
    let fields_set = estimate_fields(data);
    let metadata = data.update.metadata.as_ref();
    let estimate = OutputTokenEstimateRequest {
        metadata: metadata.and_then(Option::as_ref).map(|payload| &payload.0),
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
        model_fields_set: &fields_set,
    };
    enforce_estimate_admin_only(&estimate, stored, deps.auth, ManagementEntity::Key)
        .map_err(|error| limit_inputs_failure(&error))?;
    let batch_fields = batch_fields(data);
    let batch = BatchLimitRequest {
        metadata: metadata.and_then(Option::as_ref).map(|payload| &payload.0),
        model_fields_set: &batch_fields,
    };
    enforce_batch_admin_only(&batch, stored, deps.auth, ManagementEntity::Key)
        .map_err(|error| limit_inputs_failure(&error))
}

// An omitted metadata member leaves the stored batch limit in force, so the gate has nothing to compare.
fn batch_fields(data: &UpdateKeyRequest) -> BTreeSet<BatchEnqueuedTokenLimitField> {
    let mut fields = BTreeSet::new();
    if data.update.metadata.is_some() {
        fields.insert(BatchEnqueuedTokenLimitField::Metadata);
    }
    fields
}

pub(super) async fn validate_key_admin_access(
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
    team_caller: &TeamCaller,
    is_proxy_admin: bool,
    change: KeyChange,
) -> Result<(), CaughtFailure> {
    let caller_id = deps.caller.user_id.as_deref();
    let caller_is_creator = caller_id.is_some_and(|id| {
        existing.created_by.as_deref() == Some(id) && existing.user_id.as_deref() == Some(id)
    });
    let can_skip = (caller_is_creator || existing.team_id.is_some())
        && !(change.is_budget_change || change.is_project_change);
    if is_proxy_admin || can_skip {
        return Ok(());
    }
    let route = if change.is_budget_change {
        "/key/update (max_budget/spend)"
    } else {
        "/key/update"
    };
    let hashed_token = existing
        .token
        .as_ref()
        .map(|token| token.expose_secret().to_owned());
    deps.checks
        .key_admin_access(deps.caller, team_caller, hashed_token.as_deref(), route)
        .await
}
