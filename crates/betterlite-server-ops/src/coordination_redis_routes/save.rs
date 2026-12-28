use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::{JsonValue, Section};
use betterlite_server_base::audit_events::enums::AuditAction;
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;

use crate::coordination_redis_routes::audit::{
    AuditAdmission, AuditCallerKey, CoordinationRedisAuditEntry,
};
use crate::coordination_redis_routes::database::GeneralSettingsRows;
use crate::coordination_redis_routes::errors::RouteError;
use crate::coordination_redis_routes::reply::{SUCCESS_MESSAGE, SaveResponse};
use crate::coordination_redis_routes::settings::{COORDINATION_REDIS_KEY, SettingsFailure};
use crate::coordination_redis_routes::state::CoordinationRedisRoutesState;

// LiteLLM's update handler: database and storage guards, merge, validate, config ownership, then the row.
pub async fn save(
    state: &CoordinationRedisRoutesState,
    principal: &Principal,
    incoming: &JsonValue,
    litellm_changed_by: Option<&str>,
) -> Result<Response, RouteError> {
    let Some(database) = state.database.as_deref() else {
        return Err(RouteError::NoDatabase);
    };
    let enabled = match state.settings.live() {
        Some(live) => live.config.lock().await.store_model_in_db,
        None => state.config.store_model_in_db_enabled(),
    };
    if !enabled {
        return Err(RouteError::StorageDisabled);
    }
    let saved = state.settings.current().await.map_err(RouteError::Read)?;
    let settings = state.settings.merge_over_saved(incoming, saved.as_ref());
    state
        .settings
        .validated_params(&settings)
        .await
        .map_err(RouteError::from_validation)?;
    reject_owned(state, &settings).await?;
    store_and_audit(state, database, principal, &settings, litellm_changed_by).await
}

// reject_config_owned_writes over general_settings.coordination_redis, before any row is read.
async fn reject_owned(
    state: &CoordinationRedisRoutesState,
    settings: &JsonValue,
) -> Result<(), RouteError> {
    let changed = BTreeMap::from([(COORDINATION_REDIS_KEY.to_owned(), settings.clone())]);
    let live = match state.settings.live() {
        Some(inputs) => Some(inputs.config.lock().await),
        None => None,
    };
    let config = live.as_deref().unwrap_or(&state.config);
    match config.reject_config_owned_writes(Section::GeneralSettings, &changed) {
        Ok(()) => Ok(()),
        Err(ConfigStateError::ConfigOwned(detail)) => Err(RouteError::ConfigOwned(detail)),
        Err(error) => Err(RouteError::Internal(error.to_string())),
    }
}

// The persisted row wins for every other key; only coordination_redis is replaced.
async fn store_and_audit(
    state: &CoordinationRedisRoutesState,
    database: &dyn GeneralSettingsRows,
    principal: &Principal,
    settings: &JsonValue,
    litellm_changed_by: Option<&str>,
) -> Result<Response, RouteError> {
    let general = database.read().await.map_err(RouteError::Read)?;
    let before = general
        .as_ref()
        .and_then(|row| row.get(COORDINATION_REDIS_KEY))
        .filter(|value| value.is_object())
        .cloned();
    let row = merged_row(general, settings)?;
    database.write(&row).await.map_err(RouteError::Write)?;
    state
        .invalidation
        .invalidate()
        .await
        .map_err(RouteError::Write)?;
    submit_audit(
        state,
        principal,
        before.as_ref(),
        settings,
        litellm_changed_by,
    )?;
    Ok(success(state, settings))
}

fn merged_row(general: Option<JsonValue>, settings: &JsonValue) -> Result<JsonValue, RouteError> {
    let mut row = match general {
        Some(value) if value.is_object() => value,
        Some(_invalid) => return Err(RouteError::Read(SettingsFailure::NotAnObject)),
        None => JsonValue::Object(BTreeMap::<String, JsonValue>::new().into_iter().collect()),
    };
    if let JsonValue::Object(members) = &mut row {
        members.insert(COORDINATION_REDIS_KEY.to_owned(), settings.clone());
    }
    Ok(row)
}

// LiteLLM checks is_audit_logging_enabled before the row is built, and never after a failed save.
fn submit_audit(
    state: &CoordinationRedisRoutesState,
    principal: &Principal,
    before: Option<&JsonValue>,
    after: &JsonValue,
    litellm_changed_by: Option<&str>,
) -> Result<(), RouteError> {
    if !state.audit.enabled() {
        return Ok(());
    }
    let action = if before.is_some() {
        AuditAction::Updated
    } else {
        AuditAction::Created
    };
    let key = key_view(principal)?;
    let entry = CoordinationRedisAuditEntry {
        action,
        litellm_changed_by: litellm_changed_by.map(str::to_owned),
        user_id: key.user_id,
        api_key: key.api_key,
        before_value: audit_text(state, before),
        updated_values: audit_text(state, Some(after)),
    };
    match state.audit.submit(entry) {
        AuditAdmission::Rejected => {
            tracing::error!("the coordination Redis settings audit row was rejected by the queue");
        }
        AuditAdmission::Disabled | AuditAdmission::Accepted => {}
    }
    Ok(())
}

fn key_view(principal: &Principal) -> Result<AuditCallerKey, RouteError> {
    let Some(key) = principal.source_key.0.as_ref() else {
        return Ok(AuditCallerKey::default());
    };
    let value =
        serde_json::to_value(key).map_err(|error| RouteError::Internal(error.to_string()))?;
    serde_json::from_value(value).map_err(|error| RouteError::Internal(error.to_string()))
}

// Every before/after value is masked; only the key set survives for the audit table.
fn audit_text(state: &CoordinationRedisRoutesState, settings: Option<&JsonValue>) -> String {
    let masked = state.settings.mask(settings);
    format!("{{\"settings\":{masked}}}")
}

fn success(state: &CoordinationRedisRoutesState, settings: &JsonValue) -> Response {
    (
        StatusCode::OK,
        Json(SaveResponse {
            message: SUCCESS_MESSAGE,
            status: "success",
            settings: state.settings.values(Some(settings)),
        }),
    )
        .into_response()
}
