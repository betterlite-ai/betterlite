use std::convert::Infallible;
use std::error::Error;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_db::key_repository::TokenRepositoryError;
use betterlite_db::key_repository::table::TokenTableError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::json_body::BodyError;
use serde::Serialize;

use crate::member_request_contracts::MemberContractError;
use crate::object_permissions::error::ObjectPermissionError;

pub const ACCESS_DENIED_DETAIL: &str = "You do not have access to this organization";
pub const DELETE_ROLE_DETAIL: &str = "Only proxy admins can delete organizations";
const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";

#[derive(Debug, thiserror::Error)]
pub enum LegacyError {
    #[error("the database is not connected")]
    DatabaseNotConnected,
    #[error(
        "Cannot associate a user_id to this action. Check `/key/info` to validate if 'user_id' is set."
    )]
    ActorMissing,
    #[error("organization_id is required")]
    OrganizationIdRequired,
    #[error("{field} must be a non-negative finite number. Received: {received}")]
    BudgetAmount {
        field: &'static str,
        received: String,
    },
    #[error("You do not have access to this organization")]
    AccessDenied,
    #[error("Only proxy admins can delete organizations")]
    DeleteNotAdmin,
    #[error("Organization={organization_id} not found")]
    DeleteNotFound { organization_id: String },
    #[error("Organization not found for organization_id={organization_id}")]
    UpdateNotFound { organization_id: String },
    #[error(transparent)]
    DeleteBody(#[from] BodyError),
    #[error(transparent)]
    Permission(#[from] ObjectPermissionError),
    #[error(transparent)]
    Contract(#[from] MemberContractError),
    #[error(transparent)]
    Database(#[from] DbError<Infallible>),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Token(#[from] TokenRepositoryError<Infallible>),
    #[error(transparent)]
    TokenTable(#[from] TokenTableError),
    #[error("the request body is not a JSON object")]
    BodyShape,
    #[error("the stored organization metadata is not an object")]
    MetadataShape,
    #[error("a stored token row carries no token")]
    TokenRow,
    #[error("the budget update was refused")]
    Budget(Box<Response>),
    #[error("the organization request failed")]
    Internal(#[from] Box<dyn Error + Send + Sync>),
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

#[must_use]
pub fn internal_error() -> Response {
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

fn detail_error(status: StatusCode, message: String) -> Response {
    (
        status,
        Json(ErrorBody {
            detail: ErrorDetail { error: message },
        }),
    )
        .into_response()
}

fn permission_response(error: &ObjectPermissionError, message: &str) -> Response {
    error.status_code().map_or_else(
        || {
            tracing::error!(error = %error, "the object permission preparation failed");
            internal_error()
        },
        |status| detail_error(status, message.to_owned()),
    )
}

impl IntoResponse for LegacyError {
    fn into_response(self) -> Response {
        let message = self.to_string();
        match self {
            Self::Budget(response) => *response,
            Self::DatabaseNotConnected => detail_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
            ),
            Self::ActorMissing | Self::OrganizationIdRequired | Self::BudgetAmount { .. } => {
                detail_error(StatusCode::BAD_REQUEST, message)
            }
            Self::AccessDenied => (
                StatusCode::FORBIDDEN,
                Json(DetailBody {
                    detail: ACCESS_DENIED_DETAIL.to_owned(),
                }),
            )
                .into_response(),
            Self::DeleteNotAdmin => {
                detail_error(StatusCode::UNAUTHORIZED, DELETE_ROLE_DETAIL.to_owned())
            }
            Self::DeleteNotFound { organization_id } => detail_error(
                StatusCode::NOT_FOUND,
                format!("Organization={organization_id} not found"),
            ),
            Self::DeleteBody(error) => error.into_response(),
            Self::Permission(error) => permission_response(&error, &message),
            error @ (Self::UpdateNotFound { .. }
            | Self::Contract(_)
            | Self::Database(_)
            | Self::Json(_)
            | Self::Token(_)
            | Self::TokenTable(_)
            | Self::BodyShape
            | Self::MetadataShape
            | Self::TokenRow
            | Self::Internal(_)) => {
                tracing::error!(error = %error, "the organization request failed");
                internal_error()
            }
        }
    }
}
