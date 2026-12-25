use axum::http::StatusCode;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_logging::callback_config::CallbackVars;
use betterlite_logging::callback_config::family::{
    conflicting_span_scope_error, cross_entry_family_error,
};
use betterlite_models::decisions::Json;

use crate::member_request_contracts::callbacks::AddTeamCallback;
use crate::team_callback_policy::audit::TeamCallbackChange;
use crate::team_callback_policy::error::{ErrorDetail, HttpFailure, TeamCallbackError};
use crate::team_callback_policy::validate_team_callback;
use crate::team_callbacks::TeamCallbackDeps;
use crate::team_callbacks::error::CallbackFailure;
use crate::team_callbacks::metadata::{
    callback_type_text, has_pair, logging_entries, set_logging, stored_entry_vars, team_metadata,
};
use crate::team_callbacks::store::{allowed_team, written_metadata};

// add_team_callbacks after the route's database check, in the order the Python body runs it
pub async fn add_team_callback(
    deps: &TeamCallbackDeps<'_>,
    team_id: &str,
    data: &AddTeamCallback,
) -> Result<LiteLLMTeamTable, CallbackFailure> {
    let Some(store) = deps.store else {
        return Err(CallbackFailure::database_not_connected());
    };
    let existing = allowed_team(store, deps, team_id, StatusCode::BAD_REQUEST).await?;
    let vars = validated_vars(deps, data)?;
    let (metadata, entries) = checked_metadata(deps, &existing, &vars)?;
    if has_pair(&entries, data) {
        return Err(duplicate_pair(team_id, data));
    }
    let (before, encrypted) = appended(deps, metadata, entries, data)?;
    let updated = written_metadata(store, team_id, &encrypted, missing_team(team_id)).await?;
    completed(deps, team_id, before, &encrypted, updated).await
}

// the typed callback vars, then B1210's name and variable validation
fn validated_vars(
    deps: &TeamCallbackDeps<'_>,
    data: &AddTeamCallback,
) -> Result<CallbackVars, CallbackFailure> {
    let vars_json = serde_json::to_value(&data.callback_vars)
        .map_err(|error| CallbackFailure::internal(&error))?;
    let vars: CallbackVars =
        serde_json::from_value(vars_json).map_err(|error| CallbackFailure::internal(&error))?;
    validate_team_callback(&data.callback_name, &vars, deps.flags)
        .map_err(|error| CallbackFailure::from_team_callback(&error))?;
    Ok(vars)
}

// the stored entries and the span and family checks, run before the duplicate test
fn checked_metadata(
    deps: &TeamCallbackDeps<'_>,
    existing: &LiteLLMTeamTable,
    vars: &CallbackVars,
) -> Result<(Json, Vec<Json>), CallbackFailure> {
    let metadata = team_metadata(existing).map_err(|error| CallbackFailure::internal(&error))?;
    let entries = logging_entries(&metadata);
    let decrypted = deps
        .cipher
        .decrypt(&metadata)
        .map_err(|error| CallbackFailure::internal(&error))?;
    let stored_vars = stored_entry_vars(&logging_entries(&decrypted));
    conflicting_span_scope_error(vars, &stored_vars)
        .map_err(|error| config_failure(error.to_string()))?;
    if deps.caller.user_role != Some(UserRole::ProxyAdmin) {
        cross_entry_family_error(vars, &stored_vars)
            .map_err(|error| text_failure(error.to_string()))?;
    }
    Ok((metadata, entries))
}

// the ProxyException for an exact pair that is already registered
fn duplicate_pair(team_id: &str, data: &AddTeamCallback) -> CallbackFailure {
    let event = callback_type_text(data.callback_type);
    CallbackFailure::Proxy {
        message: format!(
            "callback_name = {} already exists in team_callback_settings, for team_id = {team_id} and event = {event}",
            data.callback_name
        ),
    }
}

// deep-copy the before metadata, append the typed dump, then encrypt the whole object
fn appended(
    deps: &TeamCallbackDeps<'_>,
    mut metadata: Json,
    mut entries: Vec<Json>,
    data: &AddTeamCallback,
) -> Result<(Json, Json), CallbackFailure> {
    let before = metadata.clone();
    let dump_json =
        serde_json::to_value(data).map_err(|error| CallbackFailure::internal(&error))?;
    let dump: Json =
        serde_json::from_value(dump_json).map_err(|error| CallbackFailure::internal(&error))?;
    entries.push(dump);
    set_logging(&mut metadata, entries);
    let encrypted = deps
        .cipher
        .encrypt(&metadata)
        .map_err(|error| CallbackFailure::internal(&error))?;
    Ok((before, encrypted))
}

// a write that matched no row answers 400 with the different-team-id message
fn missing_team(team_id: &str) -> CallbackFailure {
    CallbackFailure::from_team_callback(&TeamCallbackError::Callback {
        status: StatusCode::BAD_REQUEST,
        message: format!("Team id = {team_id} does not exist. Please use a different team id."),
    })
}

// the cache refresh and the audit projection, then the row the caller gets back
async fn completed(
    deps: &TeamCallbackDeps<'_>,
    team_id: &str,
    before: Json,
    encrypted: &Json,
    updated: LiteLLMTeamTable,
) -> Result<LiteLLMTeamTable, CallbackFailure> {
    let mut cached = LiteLLMTeamTableCachedObj {
        team: updated.clone(),
        last_refreshed_at: None,
    };
    deps.cache
        .store_team(team_id, &mut cached)
        .await
        .map_err(|error| CallbackFailure::internal(&error))?;
    deps.audit
        .emit(&TeamCallbackChange {
            team_id,
            before_metadata: &before,
            after_metadata: encrypted,
            caller: deps.identity,
            litellm_changed_by: deps.litellm_changed_by,
        })
        .map_err(|error| CallbackFailure::from_team_callback(&error))?;
    Ok(updated)
}

// _callback_config_error: HTTPException(400, detail={"error": message})
const fn config_failure(message: String) -> CallbackFailure {
    CallbackFailure::Http(HttpFailure {
        status: StatusCode::BAD_REQUEST,
        detail: ErrorDetail::Error { error: message },
    })
}

// the family check raises HTTPException(400, detail=<plain message>)
const fn text_failure(message: String) -> CallbackFailure {
    CallbackFailure::Http(HttpFailure {
        status: StatusCode::BAD_REQUEST,
        detail: ErrorDetail::Text(message),
    })
}
