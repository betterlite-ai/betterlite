use std::fmt::Display;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::error_body::unauthenticated;
use serde::Serialize;

use super::backend::{CloudZeroRunError, CloudZeroStoreError};
use super::body::{ValidationBody, ValidationIssue};

#[derive(Debug, thiserror::Error)]
pub enum CloudZeroRoutesError {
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
    #[error("Failed to retrieve CloudZero settings: {message}")]
    Retrieve { message: String },
    #[error("Failed to update CloudZero settings: {message}")]
    Update { message: String },
    #[error("Failed to initialize CloudZero settings: {message}")]
    Initialize { message: String },
    #[error("Failed to perform CloudZero dry run export: {message}")]
    DryRun { message: String },
    #[error("Failed to perform CloudZero export: {message}")]
    Export { message: String },
    #[error("Failed to delete CloudZero settings: {message}")]
    Delete { message: String },
    #[error("the request body is invalid")]
    Validation(Vec<ValidationIssue>),
}

impl CloudZeroRoutesError {
    // The three read-shaped routes re-raise LiteLLM's database and decrypt errors unchanged.
    pub(crate) fn retrieve(error: CloudZeroStoreError) -> Self {
        match error {
            CloudZeroStoreError::DatabaseMissing => Self::DatabaseMissing,
            CloudZeroStoreError::DecryptFailed => Self::DecryptFailed,
            other => Self::Retrieve {
                message: other.to_string(),
            },
        }
    }

    pub(crate) fn update(error: CloudZeroStoreError) -> Self {
        match error {
            CloudZeroStoreError::DatabaseMissing => Self::DatabaseMissing,
            CloudZeroStoreError::DecryptFailed => Self::DecryptFailed,
            other => Self::Update {
                message: other.to_string(),
            },
        }
    }

    pub(crate) fn delete(error: CloudZeroStoreError) -> Self {
        match error {
            CloudZeroStoreError::DatabaseMissing => Self::DatabaseMissing,
            CloudZeroStoreError::DecryptFailed => Self::DecryptFailed,
            other => Self::Delete {
                message: other.to_string(),
            },
        }
    }

    // init, dry-run and export catch every failure, the database's and the decrypt's included.
    pub(crate) fn initialize<Message: Display>(message: Message) -> Self {
        Self::Initialize {
            message: message.to_string(),
        }
    }

    pub(crate) fn dry_run(error: CloudZeroRunError) -> Self {
        Self::DryRun {
            message: error.to_string(),
        }
    }

    pub(crate) fn export(error: CloudZeroRunError) -> Self {
        Self::Export {
            message: error.to_string(),
        }
    }

    pub(crate) const fn status(&self) -> StatusCode {
        match self {
            Self::Unauthenticated => StatusCode::UNAUTHORIZED,
            Self::Validation(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::NoUpdateFields => StatusCode::BAD_REQUEST,
            Self::SettingsMissing | Self::DeleteMissing => StatusCode::NOT_FOUND,
            Self::DecryptFailed
            | Self::DatabaseMissing
            | Self::Retrieve { .. }
            | Self::Update { .. }
            | Self::Initialize { .. }
            | Self::DryRun { .. }
            | Self::Export { .. }
            | Self::Delete { .. } => StatusCode::INTERNAL_SERVER_ERROR,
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
            other => (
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
