use axum::http::StatusCode;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_base::team_access::access::TEAM_OR_ORG_ADMIN;

use crate::team_callback_policy::audit::TeamCallbackChange;
use crate::team_callback_policy::error::{
    ErrorDetail, HttpFailure, TeamCallbackError, unknown_team_error,
};
use crate::team_callbacks::TeamCallbackDeps;
use crate::team_callbacks::error::CallbackFailure;
use crate::team_callbacks::metadata::{
    logging_entries, set_logging, team_metadata, without_callback,
};

pub struct DeleteOutcome {
    pub message: String,
    pub success_callbacks: Vec<String>,
    pub failure_callbacks: Vec<String>,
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
    let row = store
        .find_team(team_id)
        .await
        .map_err(|error| CallbackFailure::internal(&error))?;
    let Some(row) = row else {
        return Err(CallbackFailure::from_team_callback(unknown_team_error(
            team_id,
            deps.caller.user_role,
            StatusCode::NOT_FOUND,
        )));
    };
    let allowed = deps
        .access
        .allows(deps.caller, &row.fields.base, &TEAM_OR_ORG_ADMIN)
        .await
        .map_err(|error| CallbackFailure::from_access(&error))?;
    if !allowed {
        return Err(CallbackFailure::from_team_callback(
            TeamCallbackError::TeamAccessDenied,
        ));
    }

    let mut metadata = team_metadata(&row).map_err(|error| CallbackFailure::internal(&error))?;
    let before = metadata.clone();
    let entries = logging_entries(&metadata);
    let remaining = without_callback(&entries, callback_name);
    if remaining.len() == entries.len() {
        return Err(not_registered(team_id, callback_name));
    }
    set_logging(&mut metadata, remaining);
    let encrypted = deps
        .cipher
        .encrypt(&metadata)
        .map_err(|error| CallbackFailure::internal(&error))?;
    let serialized =
        serde_json::to_string(&encrypted).map_err(|error| CallbackFailure::internal(&error))?;
    let written = store
        .write_metadata(team_id, &serialized)
        .await
        .map_err(|error| CallbackFailure::internal(&error))?;
    let Some(updated) = written else {
        return Err(CallbackFailure::from_team_callback(
            TeamCallbackError::Callback {
                status: StatusCode::NOT_FOUND,
                message: format!(
                    "Team id = {team_id} does not exist. Error removing team callback"
                ),
            },
        ));
    };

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
            before_metadata: &before,
            after_metadata: &encrypted,
            caller: deps.identity,
            litellm_changed_by: deps.litellm_changed_by,
        })
        .map_err(CallbackFailure::from_team_callback)?;
    let surviving = deps
        .cipher
        .resolve(&encrypted)
        .map_err(CallbackFailure::from_team_callback)?;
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
