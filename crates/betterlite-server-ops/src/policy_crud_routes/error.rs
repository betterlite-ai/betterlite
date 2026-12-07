use std::error::Error;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_db::policy_persistence::error::PersistenceError;
use betterlite_policy::lookup::PolicyLookupError;
use serde::Serialize;
use thiserror::Error;

use betterlite_server_base::error_body::unauthenticated;
use betterlite_server_base::json_body::BodyError;

#[derive(Debug, Error)]
#[error(transparent)]
pub struct PolicyCrudRequestError(#[from] BodyError);

impl IntoResponse for PolicyCrudRequestError {
    fn into_response(self) -> Response {
        self.0.into_response()
    }
}

#[derive(Debug, Error)]
pub enum PolicyCrudError<PolicyFailure, AttachmentFailure>
where
    PolicyFailure: Error + Send + Sync + 'static,
    AttachmentFailure: Error + Send + Sync + 'static,
{
    #[error("the request has no authenticated caller")]
    Unauthenticated,
    #[error(transparent)]
    Body(#[from] PolicyCrudRequestError),
    #[error("Database not connected")]
    NoDatabase,
    #[error("Policy with ID {policy_id} not found")]
    PolicyNotFound { policy_id: String },
    #[error("Policy '{policy_name}' not found. Create the policy first.")]
    PolicyMissing { policy_name: String },
    #[error("Attachment with ID {attachment_id} not found")]
    AttachmentNotFound { attachment_id: String },
    #[error("Policy with name '{policy_name}' already exists")]
    PolicyNameExists { policy_name: String },
    #[error(
        "Only draft versions can be updated. Publish or create a new version to change published/production."
    )]
    NotDraft,
    #[error("{message}")]
    InvalidScope { message: String },
    #[error(transparent)]
    Policy(PersistenceError<PolicyFailure>),
    #[error(transparent)]
    Attachment(PersistenceError<AttachmentFailure>),
    #[error(transparent)]
    Lookup(PolicyLookupError<PolicyFailure>),
    #[error(transparent)]
    Config(serde_json::Error),
}

#[derive(Serialize)]
struct DetailBody {
    detail: String,
}

// LiteLLM's verbose_proxy_logger.exception(<context>: %s, e) before the 500 that carries str(e)
#[must_use]
pub fn logged<PolicyFailure, AttachmentFailure>(
    context: &str,
    error: PolicyCrudError<PolicyFailure, AttachmentFailure>,
) -> PolicyCrudError<PolicyFailure, AttachmentFailure>
where
    PolicyFailure: Error + Send + Sync + 'static,
    AttachmentFailure: Error + Send + Sync + 'static,
{
    tracing::error!("{context}: {error}");
    error
}

impl<PolicyFailure, AttachmentFailure> IntoResponse
    for PolicyCrudError<PolicyFailure, AttachmentFailure>
where
    PolicyFailure: Error + Send + Sync + 'static,
    AttachmentFailure: Error + Send + Sync + 'static,
{
    fn into_response(self) -> Response {
        match self {
            Self::Body(error) => error.into_response(),
            Self::Unauthenticated => unauthenticated(),
            other @ (Self::NoDatabase
            | Self::PolicyNotFound { .. }
            | Self::PolicyMissing { .. }
            | Self::AttachmentNotFound { .. }
            | Self::PolicyNameExists { .. }
            | Self::NotDraft
            | Self::InvalidScope { .. }
            | Self::Policy(_)
            | Self::Attachment(_)
            | Self::Lookup(_)
            | Self::Config(_)) => {
                let status = if matches!(
                    &other,
                    Self::PolicyNotFound { .. }
                        | Self::PolicyMissing { .. }
                        | Self::AttachmentNotFound { .. }
                ) {
                    StatusCode::NOT_FOUND
                } else if matches!(
                    &other,
                    Self::PolicyNameExists { .. } | Self::NotDraft | Self::InvalidScope { .. }
                ) {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                };
                let detail = other.to_string();
                (status, Json(DetailBody { detail })).into_response()
            }
        }
    }
}
