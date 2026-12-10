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
    let target_id = truthy(request.user_id.as_deref());
    let target_email = truthy(request.user_email.as_deref());
    let selector = match (target_id, target_email) {
        (Some(user_id), _) => UserSelector::UserId(user_id),
        (None, Some(email)) => UserSelector::Email(email),
        (None, None) => {
            return Err(UserUpdateError::Plain(String::from(
                "Either user_id or user_email must be provided",
            )));
        }
    };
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

    let existing_metadata = existing_metadata(existing.as_ref());
    let projection = params::request_projection(request)?;
    effects
        .prepare_metadata(&projection, &mut values, &existing_metadata)
        .await?;

    params::check_finite_spend(&values)?;
    apply_object_permission(request, existing.as_ref(), &mut values, effects).await?;

    let written = write_user(target_id, target_email, &mut values, effects).await?;
    let Some(written) = written else {
        return Err(UserUpdateError::http_error(400, "Failed to update user"));
    };
    after_write(
        written,
        existing.as_ref(),
        caller,
        &values,
        data_json.contains_key("metadata"),
        effects,
    )
    .await
}

fn truthy(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.is_empty())
}

fn existing_metadata(existing: Option<&LiteLLMUserTable>) -> Row {
    existing
        .and_then(|user| user.metadata.as_ref())
        .map_or_else(Row::new, |payload| payload.0.clone())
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

async fn after_write(
    written: Written,
    existing: Option<&LiteLLMUserTable>,
    caller: &UpdateCaller<'_>,
    values: &Row,
    metadata_sent: bool,
    effects: &dyn UserUpdateEffects,
) -> Result<JsonData, UserUpdateError> {
    if values.contains_key("password") {
        match effects.revoke_ui_sessions(&written.user_id).await {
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
    let changed_by = caller.changed_by.or(caller.caller.user_id.as_deref());
    schedule_update_audit(
        effects,
        existing,
        WrittenUser {
            user_id: &written.user_id,
            bare_model: written.bare_model,
        },
        changed_by,
    )
    .await;
    if values.contains_key("spend") {
        effects.invalidate_spend(&written.user_id).await?;
    }
    if values.contains_key("max_budget") || values.contains_key("model_max_budget") || metadata_sent
    {
        effects.evict_user(&written.user_id).await?;
    }
    if values.contains_key("object_permission_id") {
        let existing_id = existing.and_then(|user| user.object_permission_id.as_deref());
        let incoming_id = values.get("object_permission_id").and_then(string_of);
        for key in entitlement_cache_keys(existing_id, incoming_id, Some(&written.user_id)) {
            if let Err(error) = effects.delete_cache_key(&key).await {
                tracing::warn!(
                    cache_key = key.as_str(),
                    error = %error,
                    "Failed to invalidate cached entitlement key"
                );
            }
        }
    }
    let mut response = written.response;
    if !written.bare_model {
        strip_password_from_response(&mut response);
    }
    Ok(response)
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
