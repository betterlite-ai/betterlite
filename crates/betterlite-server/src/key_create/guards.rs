use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;

use crate::key_access::common::common_key_access_checks;
use crate::key_access::custom_key::check_custom_key_allowed;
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
    data: &GenerateKeyRequest,
) -> Result<(), KeyCreateError> {
    let Some(Some(metadata)) = &data.base.base.metadata else {
        return Ok(());
    };
    let service_account = metadata
        .0
        .get("service_account_id")
        .is_some_and(|value| !matches!(value, JsonData::Null));
    if service_account
        && data
            .base
            .base
            .team_id
            .as_ref()
            .and_then(Option::as_ref)
            .is_none()
    {
        run.effects.service_account_team().await?;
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
    let is_admin = run.caller.is_proxy_admin();
    if run.caller.is_session_token
        && !is_admin
        && !is_ui_team_key
        && let Some(budget) = requested.max_budget
        && run.team.is_none()
    {
        return Err(KeyCreateError::http(
            400,
            format!(
                "max_budget ({}) cannot be set without specifying team_id when using a CLI session token.",
                amount_text(budget)
            ),
        ));
    }
    let ceiling = delegation_ceiling(run, is_ui_session_token);
    if !is_admin
        && !is_ui_team_key
        && let (Some(budget), Some(limit)) = (requested.max_budget, ceiling)
        && budget > limit
    {
        return Err(KeyCreateError::http(
            400,
            format!(
                "max_budget ({}) cannot exceed the caller's own max_budget ({}).",
                amount_text(budget),
                amount_text(limit)
            ),
        ));
    }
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
    )?;
    let permissions = Sent {
        supplied: data.base.base.permissions.is_some(),
        value: data.base.base.permissions.clone().flatten(),
    };
    check_permissions_access(&permissions, run.caller.delegation_caller(is_ui_team_key))?;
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
    )?;
    Ok(is_ui_team_key)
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
    let budget = SoftBudget {
        soft_budget: amount.0,
        model_max_budget,
        created_by: run.settings.actor(run.caller.user_id.as_deref()),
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
    let routes = Sent {
        supplied: allowed.is_some(),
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
    Ok(())
}

pub(super) async fn guard_alias(
    run: &CreateRun<'_>,
    fields: &mut BTreeMap<String, JsonData>,
) -> Result<(), KeyCreateError> {
    let alias = payload::text_of(fields.get("key_alias"));
    validate_key_alias_format(alias.as_deref(), run.settings.alias_rule.as_ref())?;
    run.effects.unique_alias(alias.as_deref()).await?;
    Ok(())
}

pub(super) fn guard_custom_key(
    run: &CreateRun<'_>,
    data: &GenerateKeyRequest,
) -> Result<(), KeyCreateError> {
    let custom = data.base.key_fields.key.as_ref().and_then(Option::as_ref);
    check_custom_key_allowed(custom, run.settings.key_access)?;
    let Some(secret) = custom else {
        return Ok(());
    };
    let key = secret.expose_secret();
    if !key.starts_with("sk-") {
        return Err(KeyCreateError::http(
            400,
            "Invalid key format. LiteLLM Virtual Key must start with 'sk-'.".to_owned(),
        ));
    }
    let length = i64::try_from(key.chars().count()).unwrap_or(i64::MAX);
    if length < run.settings.minimum_custom_key_length {
        let minimum = run.settings.minimum_custom_key_length;
        return Err(KeyCreateError::http(
            400,
            format!(
                "Invalid key format. LiteLLM Virtual Key must be at least {minimum} characters long."
            ),
        ));
    }
    Ok(())
}

// LiteLLM types every budget field as a float, so its messages print Python's float repr
pub(super) fn amount_text(value: Decimal) -> String {
    format!("{:?}", value.to_f64().unwrap_or(f64::NAN))
}
