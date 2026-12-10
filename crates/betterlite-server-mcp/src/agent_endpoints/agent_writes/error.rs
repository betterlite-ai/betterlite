use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::identity::FailureCode;
use serde::Serialize;
use thiserror::Error;

use super::card::AgentCardMergeError;
use super::registry::AgentWriteRegistryError;
use crate::agent_credentials::error::AgentCredentialsError;
use crate::agent_endpoints::agent_reads::AgentReadError;
use crate::agent_persistence::error::AgentPersistenceError;

#[derive(Debug, Error)]
pub(crate) enum AgentWriteError {
    #[error(transparent)]
    Persistence(#[from] AgentPersistenceError),
    #[error(transparent)]
    Read(#[from] AgentReadError),
    #[error(transparent)]
    Card(#[from] AgentCardMergeError),
    #[error(transparent)]
    Registry(#[from] AgentWriteRegistryError),
    #[error(transparent)]
    Redact(#[from] AgentCredentialsError),
    #[error("{detail}")]
    NameConflict { detail: String },
    #[error("{detail}")]
    NotFound { detail: String },
    #[error("{detail}")]
    NoDatabase { detail: &'static str },
    #[error("the identity request could not be built")]
    IdentityJson(#[source] serde_json::Error),
    #[error("the caller's identity could not be read")]
    UnreadableCaller,
    #[error("the request body is too large")]
    PayloadTooLarge,
    #[error("the agent response could not be built")]
    EmptyRedaction,
}

#[derive(Serialize)]
struct WriteErrorBody {
    detail: String,
}

impl AgentWriteError {
    pub(crate) const fn status(&self) -> StatusCode {
        match self {
            Self::Persistence(error) => persistence_status(error),
            Self::Card(error) => card_status(error),
            Self::NameConflict { .. } => StatusCode::BAD_REQUEST,
            Self::NotFound { .. } => StatusCode::NOT_FOUND,
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Read(_)
            | Self::Registry(_)
            | Self::Redact(_)
            | Self::IdentityJson(_)
            | Self::NoDatabase { .. }
            | Self::UnreadableCaller
            | Self::EmptyRedaction => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    // Only a 500 raised inside the route body is logged, as LiteLLM's generic except does.
    pub(crate) fn is_unexpected(&self) -> bool {
        self.status() == StatusCode::INTERNAL_SERVER_ERROR
            && !matches!(self, Self::NoDatabase { .. } | Self::UnreadableCaller)
    }
}

impl IntoResponse for AgentWriteError {
    fn into_response(self) -> Response {
        let status = self.status();
        let detail = self.to_string();
        (status, Json(WriteErrorBody { detail })).into_response()
    }
}

const fn persistence_status(error: &AgentPersistenceError) -> StatusCode {
    match error {
        AgentPersistenceError::Conflict(_) => StatusCode::CONFLICT,
        AgentPersistenceError::Identity(failure) => match failure.code {
            FailureCode::PolicyUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            FailureCode::IdentityDenied => StatusCode::BAD_REQUEST,
        },
        AgentPersistenceError::NotFound(_)
        | AgentPersistenceError::Database(_)
        | AgentPersistenceError::Credentials(_)
        | AgentPersistenceError::ObjectPermission(_)
        | AgentPersistenceError::Json(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

const fn card_status(error: &AgentCardMergeError) -> StatusCode {
    match error {
        AgentCardMergeError::UnsupportedProtocolVersion { .. } => StatusCode::BAD_REQUEST,
        AgentCardMergeError::Convert(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

pub(crate) fn write_failure(error: AgentWriteError, prefix: &str) -> Response {
    if error.is_unexpected() {
        tracing::error!("{prefix}: {error}");
    }
    error.into_response()
}

mod tests;
