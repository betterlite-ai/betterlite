use crate::error_body::json_error;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_config::microsoft_group_sync::GraphSettingsError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_management::scim_access_reconciliation::membership::error::ScimRosterSyncError;
use betterlite_server_management::scim_member_provision::ProvisionError;
use betterlite_server_management::scim_projections::error::ProjectionError;
use betterlite_server_management::scim_role_settings::recompute::ScimRoleError;
use betterlite_server_management::team_create::error::TeamCreateError;
use betterlite_server_management::team_request_contracts::TeamContractError;
use thiserror::Error;

#[derive(Debug, Error)]
pub(super) enum GroupError {
    #[error("Group {0} already exists")]
    Duplicate(String),
    #[error(transparent)]
    Lookup(#[from] ProjectionError),
    #[error(transparent)]
    Admission(#[from] ProvisionError),
    #[error("Group roster synchronization failed")]
    Roster(ScimRosterSyncError),
    #[error("Team creation failed")]
    Create(#[from] TeamCreateError),
    #[error("Group database unavailable")]
    Session(#[from] DbError),
    #[error("Group database update failed")]
    Write(#[from] tokio_postgres::Error),
    #[error("Invalid team record")]
    Record(#[from] TeamRecordError),
    #[error("Invalid group metadata")]
    Json(#[from] serde_json::Error),
    #[error("SCIM role update failed")]
    Role(#[from] ScimRoleError),
    #[error("Invalid team settings")]
    Settings(#[from] GraphSettingsError),
    #[error("Invalid team fields")]
    Fields(#[from] DecodeError),
    #[error("Invalid team request")]
    Request(#[from] TeamContractError),
    #[error("SCIM service identity unavailable")]
    Auth(#[from] AuthError),
}

impl IntoResponse for GroupError {
    fn into_response(self) -> Response {
        let code = match &self {
            Self::Duplicate(_) => 409,
            Self::Lookup(error) => error.status_code().as_u16(),
            Self::Admission(error) => error.status_code().as_u16(),
            Self::Create(error) => error.status(),
            Self::Roster(error) => error.status_code(),
            Self::Session(_)
            | Self::Write(_)
            | Self::Record(_)
            | Self::Json(_)
            | Self::Role(_)
            | Self::Settings(_)
            | Self::Fields(_)
            | Self::Request(_)
            | Self::Auth(_) => 500,
        };
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        json_error(
            status,
            &self.to_string(),
            "internal_server_error",
            &code.to_string(),
        )
    }
}
