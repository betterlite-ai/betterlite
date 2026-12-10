use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::user_update::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use uuid::Uuid;

use crate::key_create_caller::CreateCaller;
use crate::key_patch_fields::Row;
use crate::proxy_request_contracts::user::UpdateUserRequest;
use crate::user_fields::strip::strip_password_from_response;
use crate::user_update::audit::{WrittenUser, schedule_update_audit};
use crate::user_update::authz;
use crate::user_update::effects::{UserSelector, UserUpdateEffects};
use crate::user_update::entitlement::entitlement_cache_keys;
use crate::user_update::error::UserUpdateError;
use crate::user_update::params::{self, ParamsClock};

pub struct UpdateCaller<'caller> {
    pub caller: &'caller CreateCaller,
    pub changed_by: Option<&'caller str>,
    pub password_prevalidated: bool,
}

pub struct UpdateSettings<'settings> {
    pub config: &'settings Settings,
    pub budget_reset: &'settings BudgetResetSettings,
    pub now: DateTime<Utc>,
    pub database: &'settings TimeZoneDatabase,
}

// _update_single_user_helper: the source's step order, with every effect behind the seam.
pub async fn update_single_user(
    request: &UpdateUserRequest,
    caller: &UpdateCaller<'_>,
    settings: &UpdateSettings<'_>,
    effects: &dyn UserUpdateEffects,
) -> Result<JsonData, UserUpdateError> {
    if !effects.database_connected() {
        return Err(UserUpdateError::Plain(String::from("Not connected to DB!")));
    }
    let (targets, selector) = selectors(request)?;
    authz::check_caller_permissions(request, caller.caller)?;
    let data_json = params::request_dump(request)?;
    let clock = ParamsClock {
        now: settings.now,
        reset: settings.budget_reset,
        database: settings.database,
    };
    let mut values = params::prepare_params(request, settings.config, &clock)?;
    effects
        .hash_password(&mut values, caller.password_prevalidated)
        .await?;

    let existing = effects.find_first(selector).await?;
    authz::check_target_authz(request, caller.caller, existing.as_ref())?;
    authz::check_self_protected_fields(request, caller.caller, existing.as_ref(), &values)?;
    prepare_metadata(request, existing.as_ref(), &mut values, effects).await?;

    params::check_finite_spend(&values)?;
    apply_object_permission(request, existing.as_ref(), &mut values, effects).await?;

    let written = write_user(targets.user_id, targets.user_email, &mut values, effects).await?;
    let Some(written) = written else {
        return Err(UserUpdateError::http_error(400, "Failed to update user"));
    };
    let context = AfterWrite {
        existing: existing.as_ref(),
        caller,
        values: &values,
        metadata_sent: data_json.contains_key("metadata"),
        effects,
    };
    after_write(written, &context).await
}

struct Selectors<'request> {
    user_id: Option<&'request str>,
    user_email: Option<&'request str>,
}

// An empty selector counts as absent, so the email branch takes over when only the id is empty.
fn selectors(
    request: &UpdateUserRequest,
) -> Result<(Selectors<'_>, UserSelector<'_>), UserUpdateError> {
    let user_id = request.user_id.as_deref().filter(|text| !text.is_empty());
    let user_email = request
        .user_email
        .as_deref()
        .filter(|text| !text.is_empty());
    let selector = match (user_id, user_email) {
        (Some(id), _) => UserSelector::UserId(id),
        (None, Some(email)) => UserSelector::Email(email),
        (None, None) => {
            return Err(UserUpdateError::Plain(String::from(
                "Either user_id or user_email must be provided",
            )));
        }
    };
    Ok((
        Selectors {
            user_id,
            user_email,
        },
        selector,
    ))
}

fn existing_metadata(existing: Option<&LiteLLMUserTable>) -> Row {
    existing
        .and_then(|user| user.metadata.as_ref())
        .map_or_else(Row::new, |payload| payload.0.clone())
}

async fn prepare_metadata(
    request: &UpdateUserRequest,
    existing: Option<&LiteLLMUserTable>,
    values: &mut Row,
    effects: &dyn UserUpdateEffects,
) -> Result<(), UserUpdateError> {
    let existing_metadata = existing_metadata(existing);
    let projection = params::request_projection(request)?;
    effects
        .prepare_metadata(&projection, values, &existing_metadata)
        .await
}

async fn apply_object_permission(
    request: &UpdateUserRequest,
    existing: Option<&LiteLLMUserTable>,
    values: &mut Row,
    effects: &dyn UserUpdateEffects,
) -> Result<(), UserUpdateError> {
    if values.contains_key("object_permission") {
        let existing_id = existing.and_then(|user| user.object_permission_id.as_deref());
        if let Some(permission_id) = effects
            .upsert_object_permission(values, existing_id)
            .await?
        {
            values.insert(
                "object_permission_id".to_owned(),
                JsonData::String(permission_id),
            );
        }
        return Ok(());
    }
    if params::clears_object_permission(request) {
        values.insert("object_permission_id".to_owned(), JsonData::Null);
    }
    Ok(())
}

struct Written {
    response: JsonData,
    user_id: String,
    bare_model: bool,
}

// The id branch, the email first-match branch and the email insert branch, with the second email read kept.
async fn write_user(
    target_id: Option<&str>,
    target_email: Option<&str>,
    values: &mut Row,
    effects: &dyn UserUpdateEffects,
) -> Result<Option<Written>, UserUpdateError> {
    let Some(user_id) = target_id else {
        let Some(email) = target_email else {
            return Ok(None);
        };
        return write_by_email(email, values, effects).await;
    };
    values.insert("user_id".to_owned(), JsonData::String(user_id.to_owned()));
    let response = effects.update_user(user_id, values).await?;
    Ok(response.map(|response| Written {
        response,
        user_id: user_id.to_owned(),
        bare_model: false,
    }))
}

async fn write_by_email(
    email: &str,
    values: &mut Row,
    effects: &dyn UserUpdateEffects,
) -> Result<Option<Written>, UserUpdateError> {
    // Authorization read the first match already; this second read keeps the source's race window.
    let matches = effects.email_matches(email).await?;
    if let Some(first) = matches.first() {
        values.insert(
            "user_id".to_owned(),
            JsonData::String(first.user_id.clone()),
        );
        let response = effects.update_user(&first.user_id, values).await?;
        return Ok(response.map(|response| Written {
            response,
            user_id: first.user_id.clone(),
            bare_model: false,
        }));
    }
    let user_id = Uuid::new_v4().to_string();
    values.insert("user_id".to_owned(), JsonData::String(user_id.clone()));
    values.insert("user_email".to_owned(), JsonData::String(email.to_owned()));
    let response = effects.insert_user(values).await?;
    Ok(response.map(|response| Written {
        response,
        user_id,
        bare_model: true,
    }))
}

// Everything after the write reads, so one struct keeps the phases from piling up parameters.
struct AfterWrite<'after> {
    existing: Option<&'after LiteLLMUserTable>,
    caller: &'after UpdateCaller<'after>,
    values: &'after Row,
    metadata_sent: bool,
    effects: &'after dyn UserUpdateEffects,
}

// The source's post-write sequence: revocation and audit warn, spend and eviction surface, cache deletes warn.
async fn after_write(
    written: Written,
    context: &AfterWrite<'_>,
) -> Result<JsonData, UserUpdateError> {
    revoke_after_password(&written, context).await;
    schedule_written_audit(&written, context).await;
    invalidate_spend_after(&written, context).await?;
    evict_after(&written, context).await?;
    invalidate_entitlements(&written, context).await;
    Ok(strip_written_response(written))
}

async fn revoke_after_password(written: &Written, context: &AfterWrite<'_>) {
    if !context.values.contains_key("password") {
        return;
    }
    match context.effects.revoke_ui_sessions(&written.user_id).await {
        Ok(revoked) => {
            tracing::info!(
                user_id = %written.user_id,
                revoked,
                "Revoked UI sessions after an admin password change"
            );
        }
        Err(error) => {
            tracing::error!(
                user_id = %written.user_id,
                error = %error,
                "Failed to revoke UI session keys; existing sessions remain valid until they expire"
            );
        }
    }
}

async fn schedule_written_audit(written: &Written, context: &AfterWrite<'_>) {
    let changed_by = context
        .caller
        .changed_by
        .or(context.caller.caller.user_id.as_deref());
    schedule_update_audit(
        context.effects,
        context.existing,
        &WrittenUser {
            user_id: &written.user_id,
            bare_model: written.bare_model,
        },
        changed_by,
    )
    .await;
}

async fn invalidate_spend_after(
    written: &Written,
    context: &AfterWrite<'_>,
) -> Result<(), UserUpdateError> {
    if context.values.contains_key("spend") {
        context.effects.invalidate_spend(&written.user_id).await?;
    }
    Ok(())
}

async fn evict_after(written: &Written, context: &AfterWrite<'_>) -> Result<(), UserUpdateError> {
    if context.values.contains_key("max_budget")
        || context.values.contains_key("model_max_budget")
        || context.metadata_sent
    {
        context.effects.evict_user(&written.user_id).await?;
    }
    Ok(())
}

async fn invalidate_entitlements(written: &Written, context: &AfterWrite<'_>) {
    if !context.values.contains_key("object_permission_id") {
        return;
    }
    let existing_id = context
        .existing
        .and_then(|user| user.object_permission_id.as_deref());
    let incoming_id = context
        .values
        .get("object_permission_id")
        .and_then(string_of);
    for key in entitlement_cache_keys(existing_id, incoming_id, Some(&written.user_id)) {
        if let Err(error) = context.effects.delete_cache_key(&key).await {
            tracing::warn!(
                cache_key = key.as_str(),
                error = %error,
                "Failed to invalidate cached entitlement key"
            );
        }
    }
}

fn strip_written_response(written: Written) -> JsonData {
    let mut response = written.response;
    if !written.bare_model {
        strip_password_from_response(&mut response);
    }
    response
}

fn string_of(value: &JsonData) -> Option<&str> {
    match value {
        JsonData::String(text) => Some(text),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::Array(_)
        | JsonData::Object(_) => None,
    }
}
