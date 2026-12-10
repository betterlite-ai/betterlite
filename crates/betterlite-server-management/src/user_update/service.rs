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
use crate::user_update::authz;
use crate::user_update::effects::{UserSelector, UserUpdateEffects};
use crate::user_update::error::UserUpdateError;
use crate::user_update::params::{self, ParamsClock};

mod after;

use self::after::after_write;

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

    let Some(written) =
        write_user(targets.user_id, targets.user_email, &mut values, effects).await?
    else {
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
    Ok(response.map(|payload| Written {
        response: payload,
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
        return Ok(response.map(|payload| Written {
            response: payload,
            user_id: first.user_id.clone(),
            bare_model: false,
        }));
    }
    let user_id = Uuid::new_v4().to_string();
    values.insert("user_id".to_owned(), JsonData::String(user_id.clone()));
    values.insert("user_email".to_owned(), JsonData::String(email.to_owned()));
    let response = effects.insert_user(values).await?;
    Ok(response.map(|payload| Written {
        response: payload,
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
