use std::convert::Infallible;

use betterlite_db::key_user_writes::KeyUserWriteError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_secrets::error::SecretError;

use betterlite_server_management::access_group_sync::key::KeySyncError;
use betterlite_server_management::key_access::error::DetailShape;
use betterlite_server_management::key_policy_fields::ClockError;
use betterlite_server_management::key_policy_fields::generate::GenerateError;
use betterlite_server_management::key_policy_fields::model_budget::ModelBudgetError;
use betterlite_server_management::key_policy_fields::rotation::RotationError;
use betterlite_server_management::router_weight_references::error::RouterWeightError;

use super::saved_token::SavedTokenError;
use super::writes::WriteError;

// The failures inside LiteLLM's try block; its catch turns them into HTTP 500, except the rotation alias 400.
#[derive(Debug, thiserror::Error)]
pub enum GenerationFailure {
    #[error(transparent)]
    Write(#[from] KeyUserWriteError),
    #[error(transparent)]
    Sync(#[from] KeySyncError),
    #[error(transparent)]
    Session(#[from] DbError<Infallible>),
    #[error(transparent)]
    SavedToken(#[from] SavedTokenError),
    #[error(transparent)]
    Rotation(#[from] RotationError),
    #[error(transparent)]
    Column(#[from] WriteError),
}

// The failures generate_key_helper_fn raises, with the answer LiteLLM's caller maps for each.
#[derive(Debug, thiserror::Error)]
pub enum KeyPersistenceError {
    #[error(
        "Connect Proxy to database to generate keys - https://docs.litellm.ai/docs/proxy/virtual_keys "
    )]
    NoDatabase,
    #[error(transparent)]
    RouterWeights(#[from] RouterWeightError),
    #[error(transparent)]
    ModelBudget(#[from] ModelBudgetError),
    #[error(transparent)]
    Clock(#[from] ClockError),
    #[error(transparent)]
    Windows(#[from] GenerateError),
    #[error("the generated key payload cannot be encoded")]
    Encode(#[from] serde_json::Error),
    #[error("the generated key cannot draw its random bytes")]
    Random(#[from] SecretError),
    #[error("{message}")]
    Http { status: u16, message: String },
    #[error("{0}")]
    RotationAlias(Box<ProxyException>),
    #[error("Internal Server Error.")]
    Raised(#[source] Box<GenerationFailure>),
}

impl KeyPersistenceError {
    // An HTTPException and the rotation ProxyException pass through the catch; every other failure becomes the 500 body.
    #[must_use]
    pub fn caught(error: GenerationFailure) -> Self {
        if let GenerationFailure::Write(write) = &error
            && let Some(status) = write.http_status()
        {
            return Self::Http {
                status,
                message: write.to_string(),
            };
        }
        if let GenerationFailure::Rotation(RotationError::AliasRequired(exception)) = error {
            return Self::RotationAlias(exception);
        }
        Self::Raised(Box::new(error))
    }

    // The status and detail shape the source raises; None keeps the failure's type for the route mapper.
    #[must_use]
    pub fn response(&self) -> (Option<u16>, Option<DetailShape>) {
        match self {
            Self::RouterWeights(error) => {
                (error.status_code().map(u16::from), Some(DetailShape::Text))
            }
            Self::Http { status, .. } => (Some(*status), Some(DetailShape::Error)),
            Self::Raised(_) => (Some(500_u16), Some(DetailShape::Error)),
            Self::RotationAlias(_)
            | Self::NoDatabase
            | Self::ModelBudget(_)
            | Self::Clock(_)
            | Self::Windows(_)
            | Self::Encode(_)
            | Self::Random(_) => (None, None),
        }
    }
}
