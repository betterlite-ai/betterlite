use std::convert::Infallible;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use serde::Serialize;

use super::state::PatchAccessError;
use crate::key_policy_fields::model_budget::ModelBudgetError;
use crate::member_request_contracts::MemberContractError;
use crate::object_permissions::error::ObjectPermissionError;

pub const NO_ACCESS_DETAIL: &str = "You do not have access to this organization";
const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";

#[derive(Debug, thiserror::Error)]
pub enum PatchError {
    #[error("the database is not connected")]
    DatabaseNotConnected,
    #[error(
        "Cannot associate a user_id to this action. Check `/key/info` to validate if 'user_id' is set."
    )]
    ActorMissing,
    #[error("{field} must be a non-negative finite number. Received: {received}")]
    NonFiniteBudget {
        field: &'static str,
        received: String,
    },
    #[error("{field} must be non-negative. Received: {received}")]
    NonNegativeLimit { field: &'static str, received: i64 },
    #[error(transparent)]
    Duration(#[from] ManagementGuardError),
    #[error(transparent)]
    ModelBudget(#[from] ModelBudgetError),
    #[error("organization_alias cannot be cleared; it is required")]
    AliasCleared,
    #[error("models cannot be set to null; send [] to clear it")]
    ModelsNull,
    #[error(
        "object_permission cannot be an empty object; send null to clear it, or a non-empty object to set grants"
    )]
    EmptyPermission,
    #[error(transparent)]
    Access(#[from] PatchAccessError),
    #[error("Organization not found for organization_id={organization_id}")]
    OrganizationNotFound { organization_id: String },
    #[error(transparent)]
    Permission(#[from] ObjectPermissionError),
    #[error("the budget reset time could not be computed")]
    Reset(#[from] PortError),
    #[error("the budget reset time is not a JSON string")]
    ResetValue,
    #[error("the updated organization row could not be read")]
    ResponseRow(#[source] MemberContractError),
    #[error(transparent)]
    Database(#[from] DbError<Infallible>),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("the stored organization row is not a JSON object")]
    RowShape,
    #[error("a stored mapping column is not a JSON object")]
    MappingShape,
    #[error("the object permission body is not a JSON object")]
    PermissionShape,
    #[error(transparent)]
    Team(#[from] TeamRecordError),
    #[error("the organization row disappeared before it could be updated")]
    OrganizationVanished,
    #[error("the linked budget row is missing from budget_id={budget_id}")]
    BudgetMissing { budget_id: String },
}

#[derive(Serialize)]
struct DetailBody {
    detail: String,
}

#[derive(Serialize)]
struct ErrorDetail {
    error: String,
}

#[derive(Serialize)]
struct ErrorBody {
    detail: ErrorDetail,
}

#[derive(Serialize)]
struct InternalMessage {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}

#[derive(Serialize)]
struct InternalBody {
    error: InternalMessage,
}

fn detail_text(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(DetailBody {
            detail: message.to_owned(),
        }),
    )
        .into_response()
}

fn detail_error(status: StatusCode, message: String) -> Response {
    (
        status,
        Json(ErrorBody {
            detail: ErrorDetail { error: message },
        }),
    )
        .into_response()
}

fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(InternalBody {
            error: InternalMessage {
                message: INTERNAL_MESSAGE,
                error_type: INTERNAL_TYPE,
            },
        }),
    )
        .into_response()
}

impl IntoResponse for PatchError {
    fn into_response(self) -> Response {
        let message = self.to_string();
        match &self {
            Self::DatabaseNotConnected => detail_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
            ),
            Self::ActorMissing => detail_error(StatusCode::BAD_REQUEST, message),
            Self::NonFiniteBudget { .. }
            | Self::NonNegativeLimit { .. }
            | Self::Duration(_)
            | Self::ModelBudget(_)
            | Self::AliasCleared
            | Self::ModelsNull
            | Self::EmptyPermission => detail_error(StatusCode::UNPROCESSABLE_ENTITY, message),
            Self::Access(error) => access_response(error),
            Self::OrganizationNotFound { organization_id } => detail_error(
                StatusCode::NOT_FOUND,
                format!("Organization not found for organization_id={organization_id}"),
            ),
            Self::Permission(error) => permission_response(error, &message),
            Self::Reset(_)
            | Self::ResetValue
            | Self::ResponseRow(_)
            | Self::Database(_)
            | Self::Json(_)
            | Self::RowShape
            | Self::MappingShape
            | Self::PermissionShape
            | Self::Team(_)
            | Self::OrganizationVanished
            | Self::BudgetMissing { .. } => {
                tracing::error!(error = %self, "the organization patch failed");
                internal_error()
            }
        }
    }
}

fn access_response(error: &PatchAccessError) -> Response {
    match error {
        PatchAccessError::Denied => detail_text(StatusCode::FORBIDDEN, NO_ACCESS_DETAIL),
        PatchAccessError::DatabaseNotConnected => detail_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
        ),
        PatchAccessError::Internal(_) => {
            tracing::error!(error = %error, "the organization access check failed");
            internal_error()
        }
    }
}

fn permission_response(error: &ObjectPermissionError, message: &str) -> Response {
    match error.status_code() {
        Some(status) => detail_error(status, message.to_owned()),
        None => {
            tracing::error!(error = %error, "the object permission preparation failed");
            internal_error()
        }
    }
}
