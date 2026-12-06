use axum::http::StatusCode;
use betterlite_db::team_repository::decoder::{TeamRecord, TeamRecordError};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_secrets::secret_codec::diagnostics::SecretDiagnostics;
use betterlite_secrets::secret_codec::{NonceSource, StoredCipher};
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess};
use serde::Serialize;

use crate::team_callback_policy::audit::{TeamCallbackAudit, TeamCallbackChange};
use crate::team_callback_policy::error::TeamCallbackError;
use crate::team_fields::rows::{TeamObjectCache, refresh_cached_team};
use crate::team_logging_controls::caller::LoggingCaller;
use crate::team_logging_controls::error::TeamLoggingError;
use crate::team_logging_controls::metadata::{disable_callbacks, stored_metadata};
use crate::team_logging_controls::store::TeamLoggingStore;

pub struct DisableDeps<'deps> {
    pub store: Option<&'deps dyn TeamLoggingStore>,
    pub access: &'deps TeamAccess,
    pub cache: &'deps dyn TeamObjectCache,
    pub audit: &'deps TeamCallbackAudit,
}

pub struct DisableCall<'call> {
    pub team_id: &'call str,
    pub caller: &'call LoggingCaller,
    pub litellm_changed_by: Option<&'call str>,
}

#[derive(Debug, Serialize)]
pub struct DisableResponse {
    pub status: &'static str,
    pub message: String,
    pub data: DisableData,
}

#[derive(Debug, Serialize)]
pub struct DisableData {
    pub team_id: String,
    pub success_callbacks: Vec<String>,
    pub failure_callbacks: Vec<String>,
}

pub async fn disable_team_logging<N, D>(
    deps: &DisableDeps<'_>,
    call: &DisableCall<'_>,
    cipher: &StoredCipher<N, D>,
) -> Result<DisableResponse, TeamLoggingError>
where
    N: NonceSource + Send + Sync,
    D: SecretDiagnostics + Send + Sync,
{
    let store = connected_store(deps.store)?;
    let team = existing_team(store, call.team_id).await?;
    ensure_team_admin(deps.access, call.caller, &team).await?;
    let before = stored_metadata(team.fields.base.metadata.as_ref())?;
    let after = disable_callbacks(&before, cipher)?;
    let updated = write_disabled_metadata(store, call.team_id, &after).await?;
    refresh_cached_record(&updated, deps.cache).await?;
    deps.audit.emit(&TeamCallbackChange {
        team_id: call.team_id,
        before_metadata: &before,
        after_metadata: &after,
        caller: &call.caller.identity(),
        litellm_changed_by: call.litellm_changed_by,
    })?;
    Ok(disabled_response(updated, call.team_id))
}

fn connected_store(
    store: Option<&dyn TeamLoggingStore>,
) -> Result<&dyn TeamLoggingStore, TeamLoggingError> {
    let Some(connected) = store else {
        return Err(TeamLoggingError::from(TeamCallbackError::Callback {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: String::from("No db connected"),
        }));
    };
    Ok(connected)
}

// the existence check comes before authorization here: disable must not hide a missing team from any caller
async fn existing_team(
    store: &dyn TeamLoggingStore,
    team_id: &str,
) -> Result<LiteLLMTeamTable, TeamLoggingError> {
    let Some(team) = store.find_team(team_id).await? else {
        return Err(TeamLoggingError::from(TeamCallbackError::Callback {
            status: StatusCode::NOT_FOUND,
            message: format!("Team id = {team_id} does not exist."),
        }));
    };
    Ok(team)
}

async fn ensure_team_admin(
    access: &TeamAccess,
    caller: &LoggingCaller,
    team: &LiteLLMTeamTable,
) -> Result<(), TeamLoggingError> {
    let allowed = access
        .allows(&caller.team_caller(), &team.fields.base, &TEAM_OR_ORG_ADMIN)
        .await?;
    if !allowed {
        return Err(TeamLoggingError::from(TeamCallbackError::TeamAccessDenied));
    }
    Ok(())
}

async fn write_disabled_metadata(
    store: &dyn TeamLoggingStore,
    team_id: &str,
    metadata: &Json,
) -> Result<LiteLLMTeamTable, TeamLoggingError> {
    let encoded =
        serde_json::to_string(metadata).map_err(|source| TeamLoggingError::Metadata { source })?;
    let Some(updated) = store.update_metadata(team_id, &encoded).await? else {
        return Err(TeamLoggingError::from(TeamCallbackError::Callback {
            status: StatusCode::NOT_FOUND,
            message: format!("Team id = {team_id} does not exist. Error updating team logging"),
        }));
    };
    Ok(updated)
}

async fn refresh_cached_record(
    updated: &LiteLLMTeamTable,
    cache: &dyn TeamObjectCache,
) -> Result<(), TeamLoggingError> {
    let updated_record =
        serde_json::to_vec(updated).map_err(|source| TeamLoggingError::Metadata { source })?;
    let Some(record) = TeamRecord::parse(&updated_record)? else {
        return Err(TeamLoggingError::from(TeamRecordError::NotAnObject));
    };
    // DualCache swallows a cache write failure, so the committed update still succeeds without the refresh
    if let Err(error) = refresh_cached_team(&record, cache).await {
        tracing::warn!("Failed to refresh the cached team after disabling logging: {error}");
    }
    Ok(())
}

fn disabled_response(updated: LiteLLMTeamTable, team_id: &str) -> DisableResponse {
    DisableResponse {
        status: "success",
        message: format!("Logging disabled for team {team_id}"),
        data: DisableData {
            team_id: updated.fields.base.team_id,
            success_callbacks: Vec::new(),
            failure_callbacks: Vec::new(),
        },
    }
}
