use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use rust_decimal::Decimal;

use crate::key_access::common::common_key_access_checks;
use crate::key_access::logging_metadata::check_key_logging_config;
use crate::key_delegation::budget::check_budget_ceilings;
use crate::key_delegation::permissions::check_permissions_access;
use crate::key_delegation::request::Sent;
use crate::key_delegation::routes::check_routes_permission;
use crate::key_fields::request::GenerateKeyRequest;
use crate::key_policy_fields::alias::validate_key_alias_format;
use crate::management_guards::amounts::Amount as LimitAmount;
use crate::management_guards::caller::check_guardrail_opt_out;
use crate::management_guards::duration::validate_budget_duration;

use super::caller::CreateCaller;
use super::effects::SoftBudget;
use super::error::KeyCreateError;
use super::payload;
use super::service::CreateRun;

// the caller-supplied values the later guards compare against, captured before defaults fill them
pub(super) struct Requested {
    max_budget: Option<Decimal>,
    team_id: Option<String>,
    metadata: Option<Payload>,
}

impl Requested {
    pub(super) fn capture(data: &GenerateKeyRequest) -> Self {
        Self {
            max_budget: data.base.base.max_budget.clone().flatten().map(|a| a.0),
            team_id: data.base.base.team_id.clone().flatten(),
            metadata: data.base.base.metadata.clone().flatten(),
        }
    }
}

pub(super) fn guard_request(
    run: &CreateRun<'_>,
    data: &GenerateKeyRequest,
) -> Result<(), KeyCreateError> {
    common_key_access_checks(&run.caller.team_caller(), &data.base, None)?;
    validate_budget_duration(
        data.base
            .base
            .budget_duration
            .as_ref()
            .and_then(Option::as_deref),
        StatusCode::BAD_REQUEST,
        run.settings.budget_reset,
        ResetClocks {
            reset_now: run.now,
            calendar_now: run.now,
            calendar_timezone: None,
        },
        run.settings.database_tz,
    )?;
    check_key_logging_config(
        data.base.base.metadata.as_ref().and_then(Option::as_ref),
        run.settings.flags,
    )?;
    if matches!(
        data.base.key_fields.throttle_on_budget_exceeded,
        Some(Some(true))
    ) && !run.caller.is_proxy_admin()
    {
        return Err(KeyCreateError::http(
            403,
            "Only proxy admins can enable throttle_on_budget_exceeded on a key.".to_owned(),
        ));
    }
    Ok(())
}

pub(super) async fn guard_service_account(
    run: &CreateRun<'_>,
    metadata: Option<&Payload>,
    team_assigned: bool,
) -> Result<(), KeyCreateError> {
    let service_account = metadata.and_then(|payload| payload.0.get("service_account_id"));
    if service_account.is_some_and(|value| !matches!(value, JsonData::Null)) && !team_assigned {
        return run.effects.service_account_team().await;
    }
    Ok(())
}

fn delegation_ceiling(run: &CreateRun<'_>, is_ui_session_token: bool) -> Option<Decimal> {
    if is_ui_session_token && let Some(ceiling) = run.caller.user_max_budget {
        return Some(ceiling);
    }
    if let Some(ceiling) = run.caller.max_budget {
        return Some(ceiling);
    }
    if run.caller.is_session_token {
        return run.team.and_then(|team| team.team.fields.base.max_budget);
    }
    None
}

pub(super) fn guard_delegation(
    run: &CreateRun<'_>,
    data: &GenerateKeyRequest,
    requested: &Requested,
) -> Result<bool, KeyCreateError> {
    let is_ui_session_token = run.caller.is_ui_session_token();
    let is_ui_team_key = is_ui_session_token && requested.team_id.is_some();
    let enforced = !run.caller.is_proxy_admin() && !is_ui_team_key;
    guard_session_budget(run, requested, enforced)?;
    let ceiling = delegation_ceiling(run, is_ui_session_token);
    guard_budget_ceiling(run, requested, ceiling, enforced)?;
    guard_budget_windows(run, data, ceiling, is_ui_team_key)?;
    guard_permissions(run, data, is_ui_team_key)?;
    guard_global_guardrails(run, data, requested)?;
    Ok(is_ui_team_key)
}

fn guard_session_budget(
    run: &CreateRun<'_>,
    requested: &Requested,
    enforced: bool,
) -> Result<(), KeyCreateError> {
    if run.caller.is_session_token
        && enforced
        && let Some(budget) = requested.max_budget
        && run.team.is_none()
    {
        return Err(KeyCreateError::http(
            400,
            format!(
                "max_budget ({:?}) cannot be set without specifying team_id when using a CLI session token.",
                budget.to_f64().unwrap_or(f64::NAN)
            ),
        ));
    }
    Ok(())
}

fn guard_budget_ceiling(
    run: &CreateRun<'_>,
    requested: &Requested,
    ceiling: Option<Decimal>,
    enforced: bool,
) -> Result<(), KeyCreateError> {
    if enforced
        && let (Some(budget), Some(limit)) = (requested.max_budget, ceiling)
        && budget > limit
    {
        return Err(KeyCreateError::http(
            400,
            format!(
                "max_budget ({:?}) cannot exceed the caller's own max_budget ({:?}).",
                budget.to_f64().unwrap_or(f64::NAN),
                limit.to_f64().unwrap_or(f64::NAN)
            ),
        ));
    }
    Ok(())
}

fn guard_budget_windows(
    run: &CreateRun<'_>,
    data: &GenerateKeyRequest,
    ceiling: Option<Decimal>,
    is_ui_team_key: bool,
) -> Result<(), KeyCreateError> {
    let windows = data
        .base
        .base
        .budget_limits
        .as_ref()
        .and_then(Option::as_ref)
        .map(|entries| {
            entries
                .iter()
                .map(|entry| LimitAmount::Finite(entry.max_budget))
                .collect::<Vec<LimitAmount>>()
        });
    check_budget_ceilings(
        windows.as_deref(),
        ceiling.map(LimitAmount::Finite),
        run.caller.delegation_caller(is_ui_team_key),
        run.team.is_some(),
    )
}

fn guard_permissions(
    run: &CreateRun<'_>,
    data: &GenerateKeyRequest,
    is_ui_team_key: bool,
) -> Result<(), KeyCreateError> {
    let permissions = Sent {
        supplied: data.base.base.permissions.is_some(),
        value: data.base.base.permissions.clone().flatten(),
    };
    check_permissions_access(&permissions, run.caller.delegation_caller(is_ui_team_key))
}

fn guard_global_guardrails(
    run: &CreateRun<'_>,
    data: &GenerateKeyRequest,
    requested: &Requested,
) -> Result<(), KeyCreateError> {
    let metadata = requested
        .metadata
        .as_ref()
        .map(|payload| JsonData::Object(payload.0.clone()));
    check_guardrail_opt_out(
        run.principal,
        data.base
            .key_fields
            .disable_global_guardrails
            .clone()
            .flatten(),
        metadata.as_ref(),
        None,
        "key",
    )
}

pub(super) async fn create_soft_budget(
    run: &CreateRun<'_>,
    data: &GenerateKeyRequest,
) -> Result<Option<String>, KeyCreateError> {
    if !run.effects.has_database() {
        return Ok(None);
    }
    let Some(amount) = data.generate.soft_budget.clone().flatten() else {
        return Ok(None);
    };
    let empty = BTreeMap::new();
    let model_max_budget = data
        .base
        .base
        .model_max_budget
        .as_ref()
        .and_then(Option::as_ref)
        .map_or(&empty, |payload| &payload.0);
    // litellm_proxy_admin_name stands in for a missing caller user_id on the soft-budget row
    let budget = SoftBudget {
        soft_budget: amount.0,
        model_max_budget,
        created_by: run.caller.user_id.as_deref().or(run.settings.admin_name),
    };
    run.effects.create_soft_budget(budget).await
}

pub(super) fn guard_routes(
    fields: &BTreeMap<String, JsonData>,
    caller: &CreateCaller,
    is_ui_team_key: bool,
) -> Result<(), KeyCreateError> {
    let allowed = match fields.get("allowed_routes") {
        Some(JsonData::Array(items)) => Some(items.clone()),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::String(_)
            | JsonData::Object(_),
        ) => None,
        None => None,
    };
    // the recheck reads the resulting routes only, and an empty list grants everything as an absent one does
    let routes = Sent {
        supplied: allowed.as_ref().is_some_and(|items| !items.is_empty()),
        value: allowed,
    };
    check_routes_permission(&routes, true, caller.delegation_caller(is_ui_team_key))?;
    Ok(())
}

pub(super) async fn guard_resources(
    run: &CreateRun<'_>,
    fields: &mut BTreeMap<String, JsonData>,
) -> Result<(), KeyCreateError> {
    let team = run.team.map(|team| &team.team.fields);
    run.effects
        .validate_resources(
            fields.get_mut("object_permission"),
            team,
            run.caller.is_proxy_admin(),
        )
        .await?;
    payload::merge_permission_defaults(fields, run.settings.defaults);
    run.effects.set_object_permission(fields).await?;
    let alias = payload::text_of(fields.get("key_alias"));
    validate_key_alias_format(alias.as_deref(), run.settings.alias_rule.as_ref())?;
    run.effects.unique_alias(alias.as_deref()).await
}
