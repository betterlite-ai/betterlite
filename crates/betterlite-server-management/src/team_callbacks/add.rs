use axum::http::StatusCode;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_logging::callback_config::CallbackVars;
use betterlite_logging::callback_config::family::{
    conflicting_span_scope_error, cross_entry_family_error,
};
use betterlite_models::decisions::Json;
use betterlite_server_base::team_access::access::TEAM_OR_ORG_ADMIN;

use crate::member_request_contracts::callbacks::AddTeamCallback;
use crate::team_callback_policy::audit::TeamCallbackChange;
use crate::team_callback_policy::error::{
    ErrorDetail, HttpFailure, TeamCallbackError, unknown_team_error,
};
use crate::team_callback_policy::validate_team_callback;
use crate::team_callbacks::TeamCallbackDeps;
use crate::team_callbacks::error::CallbackFailure;
use crate::team_callbacks::metadata::{
    callback_type_text, has_pair, logging_entries, set_logging, stored_entry_vars, team_metadata,
};

// add_team_callbacks after the route's database check, in the order the Python body runs it
pub async fn add_team_callback(
    deps: &TeamCallbackDeps<'_>,
    team_id: &str,
    data: &AddTeamCallback,
) -> Result<LiteLLMTeamTable, CallbackFailure> {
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
            StatusCode::BAD_REQUEST,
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
    let vars_json = serde_json::to_value(&data.callback_vars)
        .map_err(|error| CallbackFailure::internal(&error))?;
    let vars: CallbackVars =
        serde_json::from_value(vars_json).map_err(|error| CallbackFailure::internal(&error))?;
    validate_team_callback(&data.callback_name, &vars, deps.flags)
        .map_err(CallbackFailure::from_team_callback)?;

    let mut metadata = team_metadata(&row).map_err(|error| CallbackFailure::internal(&error))?;
    let entries = logging_entries(&metadata);
    let decrypted = deps
        .cipher
        .decrypt(&metadata)
        .map_err(|error| CallbackFailure::internal(&error))?;
    let stored_vars = stored_entry_vars(&logging_entries(&decrypted));
    conflicting_span_scope_error(&vars, &stored_vars)
        .map_err(|error| config_failure(error.to_string()))?;
    if deps.caller.user_role != Some(UserRole::ProxyAdmin) {
        cross_entry_family_error(&vars, &stored_vars)
            .map_err(|error| text_failure(error.to_string()))?;
    }
    if has_pair(&entries, data) {
        let event = callback_type_text(data.callback_type);
        return Err(CallbackFailure::Proxy {
            message: format!(
                "callback_name = {} already exists in team_callback_settings, for team_id = {team_id} and event = {event}",
                data.callback_name
            ),
        });
    }

    let before = metadata.clone();
    let mut updated_entries = entries;
    let dump_json =
        serde_json::to_value(data).map_err(|error| CallbackFailure::internal(&error))?;
    let dump: Json =
        serde_json::from_value(dump_json).map_err(|error| CallbackFailure::internal(&error))?;
    updated_entries.push(dump);
    set_logging(&mut metadata, updated_entries);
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
                status: StatusCode::BAD_REQUEST,
                message: format!(
                    "Team id = {team_id} does not exist. Please use a different team id."
                ),
            },
        ));
    };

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
            after_metadata: &encrypted,
            caller: deps.identity,
            litellm_changed_by: deps.litellm_changed_by,
        })
        .map_err(CallbackFailure::from_team_callback)?;
    Ok(updated)
}

// _callback_config_error: HTTPException(400, detail={"error": message})
fn config_failure(message: String) -> CallbackFailure {
    CallbackFailure::Http(HttpFailure {
        status: StatusCode::BAD_REQUEST,
        detail: ErrorDetail::Error { error: message },
    })
}

// the family check raises HTTPException(400, detail=<plain message>)
fn text_failure(message: String) -> CallbackFailure {
    CallbackFailure::Http(HttpFailure {
        status: StatusCode::BAD_REQUEST,
        detail: ErrorDetail::Text(message),
    })
}
