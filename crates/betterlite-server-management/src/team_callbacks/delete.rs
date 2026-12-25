use axum::http::StatusCode;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;

use crate::team_callback_policy::audit::TeamCallbackChange;
use crate::team_callback_policy::error::{ErrorDetail, HttpFailure, TeamCallbackError};
use crate::team_callbacks::TeamCallbackDeps;
use crate::team_callbacks::error::CallbackFailure;
use crate::team_callbacks::metadata::{
    logging_entries, set_logging, team_metadata, without_callback,
};
use crate::team_callbacks::store::{allowed_team, written_metadata};

#[derive(Debug)]
pub struct DeleteOutcome {
    pub message: String,
    pub success_callbacks: Vec<String>,
    pub failure_callbacks: Vec<String>,
}

// the metadata before the change and its encrypted replacement, both needed by the audit and the reply
struct LoggingChange {
    before: Json,
    encrypted: Json,
}

// delete_team_callback after the route's database check, in the order the Python body runs it
pub async fn delete_team_callback(
    deps: &TeamCallbackDeps<'_>,
    team_id: &str,
    callback_name: &str,
) -> Result<DeleteOutcome, CallbackFailure> {
    let Some(store) = deps.store else {
        return Err(CallbackFailure::database_not_connected());
    };
    let existing = allowed_team(store, deps, team_id, StatusCode::NOT_FOUND).await?;
    let metadata = team_metadata(&existing).map_err(|error| CallbackFailure::internal(&error))?;
    let entries = logging_entries(&metadata);
    let remaining = without_callback(&entries, callback_name);
    if remaining.len() == entries.len() {
        return Err(not_registered(team_id, callback_name));
    }
    let change = removed(deps, metadata, remaining)?;
    let updated =
        written_metadata(store, team_id, &change.encrypted, missing_team(team_id)).await?;
    completed(deps, team_id, callback_name, updated, &change).await
}

// keep the before metadata, write the surviving entries back and encrypt the object
fn removed(
    deps: &TeamCallbackDeps<'_>,
    mut metadata: Json,
    remaining: Vec<Json>,
) -> Result<LoggingChange, CallbackFailure> {
    let before = metadata.clone();
    set_logging(&mut metadata, remaining);
    let encrypted = deps
        .cipher
        .encrypt(&metadata)
        .map_err(|error| CallbackFailure::internal(&error))?;
    Ok(LoggingChange { before, encrypted })
}

// a write that matched no row answers 404 with the Error removing team callback message
fn missing_team(team_id: &str) -> CallbackFailure {
    CallbackFailure::from_team_callback(&TeamCallbackError::Callback {
        status: StatusCode::NOT_FOUND,
        message: format!("Team id = {team_id} does not exist. Error removing team callback"),
    })
}

// the cache refresh and the audit projection, then the resolution the GET endpoint reports
async fn completed(
    deps: &TeamCallbackDeps<'_>,
    team_id: &str,
    callback_name: &str,
    updated: LiteLLMTeamTable,
    change: &LoggingChange,
) -> Result<DeleteOutcome, CallbackFailure> {
    let mut cached = LiteLLMTeamTableCachedObj {
        team: updated,
        last_refreshed_at: None,
    };
    deps.cache
        .store_team(team_id, &mut cached)
        .await
        .map_err(|error| CallbackFailure::internal(&error))?;
    deps.audit
        .emit(&TeamCallbackChange {
            team_id,
            before_metadata: &change.before,
            after_metadata: &change.encrypted,
            caller: deps.identity,
            litellm_changed_by: deps.litellm_changed_by,
        })
        .map_err(|error| CallbackFailure::from_team_callback(&error))?;
    let surviving = deps
        .cipher
        .resolve(&change.encrypted)
        .map_err(|error| CallbackFailure::from_team_callback(&error))?;
    Ok(DeleteOutcome {
        message: format!("Callback {callback_name} removed for team {team_id}"),
        success_callbacks: surviving.success_callback,
        failure_callbacks: surviving.failure_callback,
    })
}

// `_callback_error(404, f"callback_name = {callback_name} is not registered for team_id = {team_id}.")`
fn not_registered(team_id: &str, callback_name: &str) -> CallbackFailure {
    CallbackFailure::Http(HttpFailure {
        status: StatusCode::NOT_FOUND,
        detail: ErrorDetail::Error {
            error: format!(
                "callback_name = {callback_name} is not registered for team_id = {team_id}."
            ),
        },
    })
}
