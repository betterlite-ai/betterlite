use std::fmt::Display;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::error_body::unauthenticated;
use serde::Serialize;

use super::backend::CloudZeroStoreError;
use super::body::{ValidationBody, ValidationIssue};

#[derive(Debug, thiserror::Error)]
pub(crate) enum CloudZeroRoutesError {
    #[error("the caller is not authenticated")]
    Unauthenticated,
    #[error("{}", CommonProxyErrors::NotAllowedAccess.as_str())]
    Forbidden,
    #[error("At least one field must be provided for update")]
    NoUpdateFields,
    #[error("CloudZero settings not found. Please initialize settings first using /cloudzero/init")]
    SettingsMissing,
    #[error("CloudZero settings not found")]
    DeleteMissing,
    #[error("Failed to decrypt CloudZero API key. Check your salt key configuration.")]
    DecryptFailed,
    #[error("{}", CommonProxyErrors::DbNotConnectedError.as_str())]
    DatabaseMissing,
    // LiteLLM's "Failed to <action>: <error>" wrappers; action names the route's operation.
    #[error("Failed to {action}: {message}")]
    Failed {
        action: &'static str,
        message: String,
    },
    #[error("the request body is invalid")]
    Validation(Vec<ValidationIssue>),
}

impl CloudZeroRoutesError {
    // get, update and delete re-raise LiteLLM's database and decrypt errors unchanged.
    pub(crate) fn store(error: CloudZeroStoreError, action: &'static str) -> Self {
        match error {
            CloudZeroStoreError::DatabaseMissing => Self::DatabaseMissing,
            CloudZeroStoreError::DecryptFailed => Self::DecryptFailed,
            other @ CloudZeroStoreError::Row(_)
            | other @ CloudZeroStoreError::Table(_)
            | other @ CloudZeroStoreError::Database(_) => Self::Failed {
                action,
                message: other.to_string(),
            },
        }
    }

    // init, dry-run and export catch every failure, the database's and the decrypt's included.
    pub(crate) fn failed<Message>(action: &'static str, message: Message) -> Self
    where
        Message: Display,
    {
        Self::Failed {
            action,
            message: message.to_string(),
        }
    }

    pub(crate) const fn status(&self) -> StatusCode {
        match self {
            Self::Unauthenticated => StatusCode::UNAUTHORIZED,
            Self::Validation(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::NoUpdateFields => StatusCode::BAD_REQUEST,
            Self::SettingsMissing | Self::DeleteMissing => StatusCode::NOT_FOUND,
            Self::DecryptFailed | Self::DatabaseMissing | Self::Failed { .. } => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    }
}

#[derive(Serialize)]
struct DetailMessage {
    error: String,
}

#[derive(Serialize)]
struct DetailBody {
    detail: DetailMessage,
}

impl IntoResponse for CloudZeroRoutesError {
    fn into_response(self) -> Response {
        match self {
            Self::Unauthenticated => unauthenticated(),
            Self::Validation(issues) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(ValidationBody { detail: issues }),
            )
                .into_response(),
            other @ Self::Forbidden
            | other @ Self::NoUpdateFields
            | other @ Self::SettingsMissing
            | other @ Self::DeleteMissing
            | other @ Self::DecryptFailed
            | other @ Self::DatabaseMissing
            | other @ Self::Failed { .. } => (
                other.status(),
                Json(DetailBody {
                    detail: DetailMessage {
                        error: other.to_string(),
                    },
                }),
            )
                .into_response(),
        }
    }
}
