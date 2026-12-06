use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_server_base::team_access::access::TEAM_OR_ORG_ADMIN;

use crate::team_callback_policy::error::{TeamCallbackError, unknown_team_error};
use crate::team_callbacks::TeamCallbackDeps;
use crate::team_callbacks::error::CallbackFailure;
use crate::team_limits::write::TeamWriteError;

// get_data(table_name="team", query_type="find_unique") and TeamRepository.table.update(include={"object_permission": True})
#[async_trait]
pub trait TeamCallbackStore: Send + Sync {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, StoreError>;
    async fn write_metadata(
        &self,
        team_id: &str,
        metadata_json: &str,
    ) -> Result<Option<LiteLLMTeamTable>, StoreError>;
}

// the team read and its access guard, before either route touches validation, logging or credentials
pub(crate) async fn allowed_team(
    store: &dyn TeamCallbackStore,
    deps: &TeamCallbackDeps<'_>,
    team_id: &str,
    status: StatusCode,
) -> Result<LiteLLMTeamTable, CallbackFailure> {
    let found = store
        .find_team(team_id)
        .await
        .map_err(|error| CallbackFailure::internal(&error))?;
    let Some(existing) = found else {
        return Err(CallbackFailure::from_team_callback(&unknown_team_error(
            team_id,
            deps.caller.user_role,
            status,
        )));
    };
    let allowed = deps
        .access
        .allows(deps.caller, &existing.fields.base, &TEAM_OR_ORG_ADMIN)
        .await
        .map_err(|error| CallbackFailure::from_access(&error))?;
    if !allowed {
        return Err(CallbackFailure::from_team_callback(
            &TeamCallbackError::TeamAccessDenied,
        ));
    }
    Ok(existing)
}

// the serialized metadata write; a missing row answers with the route's own failure
pub(crate) async fn written_metadata(
    store: &dyn TeamCallbackStore,
    team_id: &str,
    encrypted: &Json,
    missing: CallbackFailure,
) -> Result<LiteLLMTeamTable, CallbackFailure> {
    let serialized =
        serde_json::to_string(encrypted).map_err(|error| CallbackFailure::internal(&error))?;
    let written = store
        .write_metadata(team_id, &serialized)
        .await
        .map_err(|error| CallbackFailure::internal(&error))?;
    written.ok_or(missing)
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the team table query failed: {source}")]
    Find {
        #[source]
        source: TeamQueryError,
    },
    #[error("the team metadata write failed: {source}")]
    Write {
        #[source]
        source: TeamWriteError,
    },
    #[error("the stored team row cannot be decoded")]
    Record(#[source] TeamRecordError),
    #[error("the team metadata does not serialize")]
    Metadata(#[source] serde_json::Error),
    #[error("the written team metadata is not JSON")]
    Encode(#[source] serde_json::Error),
}

impl From<TeamQueryError> for StoreError {
    fn from(source: TeamQueryError) -> Self {
        Self::Find { source }
    }
}

impl From<TeamWriteError> for StoreError {
    fn from(source: TeamWriteError) -> Self {
        Self::Write { source }
    }
}
