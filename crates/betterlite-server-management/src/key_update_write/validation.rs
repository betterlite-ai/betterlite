use super::{UpdateContext, error::UpdateError, teams::TeamChange};
use crate::key_delegation::permissions::check_permissions_access;
use crate::key_delegation::request::KeyDelegationRequest;
use crate::key_limit_policy::request::KeyLimitRequest;
use crate::key_management::error::DetailValue;
use crate::key_patch_fields::accessors::is_different_team;
use crate::key_patch_fields::soft_budget::{MAX_BUDGET, validate_budget};
use crate::key_patch_policy::deps::PatchDeps;
use betterlite_auth::auth_limit_inputs::batch::{
    BatchEnqueuedTokenLimitField, BatchLimitRequest, enforce_batch_admin_only,
};
use betterlite_auth::auth_limit_inputs::error::ManagementEntity;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_base::management_guards::amounts::Amount;
use betterlite_server_base::management_guards::caller::check_guardrail_opt_out;
use std::collections::BTreeSet;

pub(super) fn initial(data: &UpdateKeyRequest, deps: &PatchDeps<'_>) -> Result<(), UpdateError> {
    validate_budget(
        MAX_BUDGET,
        data.base
            .base
            .max_budget
            .flatten()
            .map(|amount| Amount::Finite(amount.0)),
    )?;
    let delegation = KeyDelegationRequest::from(&data.base);
    check_permissions_access(
        &delegation.permissions,
        deps.caller.delegation_caller(false),
    )?;
    Ok(())
}

pub(super) async fn existing(
    data: &UpdateKeyRequest,
    row: &LiteLLMVerificationToken,
    context: &UpdateContext<'_>,
) -> Result<(), UpdateError> {
    metadata(data, row, context.deps)?;
    if context.deps.client.is_some() {
        context
            .teams
            .permission(&context.deps.caller.team_caller(), row)
            .await?;
    }
    Ok(())
}

fn metadata(
    data: &UpdateKeyRequest,
    row: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
) -> Result<(), UpdateError> {
    let metadata = data
        .update
        .metadata
        .as_ref()
        .and_then(Option::as_ref)
        .map(|payload| &payload.0);
    let requested = metadata.cloned().map(JsonData::Object);
    let stored = JsonData::Object(row.metadata.0.clone());
    check_guardrail_opt_out(
        deps.principal,
        data.base.key_fields.disable_global_guardrails.flatten(),
        requested.as_ref(),
        Some(&stored),
        "key",
    )?;
    let mut fields = BTreeSet::new();
    if data.update.metadata.is_some() {
        fields.insert(BatchEnqueuedTokenLimitField::Metadata);
    }
    let batch = BatchLimitRequest {
        metadata,
        model_fields_set: &fields,
    };
    enforce_batch_admin_only(
        &batch,
        Some(&row.metadata.0),
        deps.auth,
        ManagementEntity::Key,
    )?;
    Ok(())
}

pub(super) async fn team(
    data: &UpdateKeyRequest,
    row: &LiteLLMVerificationToken,
    context: &UpdateContext<'_>,
) -> Result<Option<LiteLLMTeamTableCachedObj>, UpdateError> {
    let requested = data.base.base.team_id.as_ref().and_then(Option::as_deref);
    let found = match requested {
        Some(team_id) => context.teams.lookup(team_id).await?,
        None => None,
    };
    if let Some(destination) = &found
        && context.deps.client.is_some()
    {
        context
            .teams
            .limits(destination, &KeyLimitRequest::from(data))
            .await?;
    }
    if is_different_team(requested, row.team_id.as_deref()) {
        if !context.deps.llm_router_present {
            return Err(UpdateError::Http {
                status: 400,
                detail: DetailValue::Error(String::from(
                    "LLM router not found. Please set it up by passing in a valid config.yaml or adding models via the UI.",
                )),
            });
        }
        let destination = found.as_ref().ok_or_else(|| UpdateError::Http {
            status: 500,
            detail: DetailValue::Error(String::from(
                "Team object not found for team change validation",
            )),
        })?;
        context
            .teams
            .change(TeamChange {
                existing: row,
                destination,
                caller: context.deps.caller.team_caller(),
            })
            .await?;
    }
    Ok(found)
}
