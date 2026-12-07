use axum::http::StatusCode;
use betterlite_secrets::secret_codec::diagnostics::SecretDiagnostics;
use betterlite_secrets::secret_codec::{NonceSource, StoredCipher};
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess};
use serde::Serialize;

use crate::member_request_contracts::callbacks::CallbackSecrets;
use crate::team_callback_policy::error::{TeamCallbackError, unknown_team_error};
use crate::team_callback_policy::resolve::resolve_team_callbacks;
use crate::team_logging_controls::caller::LoggingCaller;
use crate::team_logging_controls::error::TeamLoggingError;
use crate::team_logging_controls::metadata::stored_metadata;
use crate::team_logging_controls::store::TeamLoggingStore;

pub struct ReadDeps<'deps> {
    pub store: Option<&'deps dyn TeamLoggingStore>,
    pub access: &'deps TeamAccess,
}

pub struct ReadCall<'call> {
    pub team_id: &'call str,
    pub caller: &'call LoggingCaller,
}

#[derive(Debug, Serialize)]
pub struct CallbackResponse {
    pub status: &'static str,
    pub data: CallbackData,
}

#[derive(Debug, Serialize)]
pub struct CallbackData {
    pub team_id: String,
    pub success_callbacks: Vec<String>,
    pub failure_callbacks: Vec<String>,
    pub callback_vars: CallbackSecrets,
}

pub async fn get_team_callbacks<N, D>(
    deps: &ReadDeps<'_>,
    call: &ReadCall<'_>,
    cipher: &StoredCipher<N, D>,
) -> Result<CallbackResponse, TeamLoggingError>
where
    N: NonceSource + Send + Sync,
    D: SecretDiagnostics + Send + Sync,
{
    let Some(store) = deps.store else {
        return Err(TeamLoggingError::from(TeamCallbackError::Callback {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: String::from("No db connected"),
        }));
    };
    // a missing team stays hidden from every caller who could not manage it either way
    let Some(team) = store.find_team(call.team_id).await? else {
        return Err(TeamLoggingError::from(unknown_team_error(
            call.team_id,
            call.caller.user_role,
            StatusCode::NOT_FOUND,
        )));
    };
    let allowed = deps
        .access
        .allows(
            &call.caller.team_caller(),
            &team.fields.base,
            &TEAM_OR_ORG_ADMIN,
        )
        .await?;
    if !allowed {
        return Err(TeamLoggingError::from(TeamCallbackError::TeamAccessDenied));
    }
    let metadata = stored_metadata(team.fields.base.metadata.as_ref())?;
    let settings = resolve_team_callbacks(&metadata, cipher)?;
    Ok(CallbackResponse {
        status: "success",
        data: CallbackData {
            team_id: call.team_id.to_owned(),
            success_callbacks: settings.success_callback,
            failure_callbacks: settings.failure_callback,
            callback_vars: settings.callback_vars,
        },
    })
}
