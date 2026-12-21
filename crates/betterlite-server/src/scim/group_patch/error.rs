use crate::error_body::json_error;
use crate::error_handlers::request::ValidationIssue;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_error::envelope::DetailBody;
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_server_management::scim_access_reconciliation::membership::error::ScimRosterSyncError;
use betterlite_server_management::scim_member_identity::error::ScimMemberIdentityError;
use betterlite_server_management::scim_member_provision::ProvisionError;
use betterlite_server_management::scim_projections::error::ProjectionError;
use betterlite_server_management::scim_role_settings::recompute::ScimRoleError;

#[derive(Debug, thiserror::Error)]
pub(super) enum PatchError {
    #[error("Invalid patch request")]
    Validation(ValidationIssue),
    #[error("displayName is required for a SCIM group")]
    RequiredName,
    #[error("Invalid patch value")]
    Value(#[from] serde_json::Error),
    #[error(transparent)]
    Group(#[from] ProjectionError),
    #[error(transparent)]
    Removal(#[from] ScimMemberIdentityError),
    #[error(transparent)]
    Admission(#[from] ProvisionError),
    #[error("Could not encode group metadata")]
    Metadata(#[from] PrivateJsonError),
    #[error("Group database unavailable")]
    Session(#[from] DbError),
    #[error("Could not update the group")]
    Update(#[from] tokio_postgres::Error),
    #[error("Invalid stored group")]
    Stored(#[from] TeamRecordError),
    #[error("{}", .0.message())]
    Roster(ScimRosterSyncError),
    #[error("Could not update group member roles")]
    Roles(#[from] ScimRoleError),
}

impl IntoResponse for PatchError {
    fn into_response(self) -> Response {
        let status = match &self {
            Self::Validation(issue) => {
                let body = DetailBody { detail: [issue] };
                return (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response();
            }
            Self::RequiredName | Self::Value(_) => StatusCode::BAD_REQUEST,
            Self::Group(error) => error.status_code(),
            Self::Removal(error) => error.status_code(),
            Self::Admission(error) => error.status_code(),
            Self::Roster(batch) => StatusCode::from_u16(batch.status_code())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Self::Session(_)
            | Self::Update(_)
            | Self::Metadata(_)
            | Self::Stored(_)
            | Self::Roles(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        json_error(
            status,
            &self.to_string(),
            "internal_server_error",
            status.as_str(),
        )
    }
}
