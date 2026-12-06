use std::fmt;

use betterlite_db::database_availability::projection::ServiceUnavailable;
use betterlite_logging::private_json::error::PrivateJsonError;

use crate::password_policy::error::PasswordError;
use crate::proxy_request_contracts::ContractError;

// A store failure keeps the classification B731 answers with, without tying the caller to the driver type.
#[derive(Debug)]
pub struct StoreError {
    outage: bool,
    unavailable: Option<ServiceUnavailable>,
    message: String,
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl StoreError {
    pub fn new(error: impl std::error::Error + Send + Sync + 'static, outage: bool) -> Self {
        Self {
            outage,
            unavailable: None,
            message: error.to_string(),
            source: Some(Box::new(error)),
        }
    }

    pub fn without_source(message: &str) -> Self {
        Self {
            outage: false,
            unavailable: None,
            message: message.to_owned(),
            source: None,
        }
    }

    #[must_use]
    pub fn with_unavailable(mut self, unavailable: ServiceUnavailable) -> Self {
        self.unavailable = Some(unavailable);
        self
    }

    #[must_use]
    pub fn unavailable(&self) -> Option<&ServiceUnavailable> {
        self.unavailable.as_ref()
    }

    #[must_use]
    pub const fn is_outage(&self) -> bool {
        self.outage
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|source| source.as_ref() as &(dyn std::error::Error + 'static))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UiSessionError {
    #[error(
        "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys"
    )]
    DatabaseNotConnected,
    #[error(
        "Passwords can only be changed from a dashboard session created by logging in with a password."
    )]
    NotPasswordSession,
    #[error("Only UI session tokens can be revoked through this endpoint.")]
    NotUiSession,
    #[error("No user is associated with this session, so there is no password to change.")]
    MissingIdentity,
    #[error(
        "This account has no password set, so there is no password to change. Passwords are set through an invitation link (POST /invitation/new)."
    )]
    MissingPassword,
    #[error("Current password is incorrect.")]
    WrongCurrentPassword,
    #[error("New password must be different from the current password.")]
    SamePassword,
    #[error("the session metadata is not a JSON object")]
    InvalidMetadata,
    #[error(transparent)]
    Password(#[from] PasswordError),
    #[error("the password request body is invalid")]
    Body(#[source] PrivateJsonError),
    #[error("the password request fields are invalid")]
    Fields(#[source] ContractError),
    #[error("the UI session store failed")]
    Store(#[source] StoreError),
    #[error("the caller identity could not be decoded")]
    Caller(#[source] serde_json::Error),
}

impl From<StoreError> for UiSessionError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl UiSessionError {
    // The status the route answers with when the error is not a password-policy envelope.
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::DatabaseNotConnected | Self::InvalidMetadata | Self::Caller(_) => 500,
            Self::Store(error) => {
                if error.is_outage() {
                    503
                } else {
                    500
                }
            }
            Self::Body(_) | Self::Fields(_) => 422,
            Self::NotPasswordSession | Self::NotUiSession => 403,
            Self::MissingIdentity
            | Self::MissingPassword
            | Self::WrongCurrentPassword
            | Self::SamePassword
            | Self::Password(_) => 400,
        }
    }

    // B731's 503 projection travels with the outage classification, so the route need not re-derive it.
    #[must_use]
    pub fn unavailable(&self) -> Option<&ServiceUnavailable> {
        match self {
            Self::Store(error) => error.unavailable(),
            Self::DatabaseNotConnected
            | Self::NotPasswordSession
            | Self::NotUiSession
            | Self::MissingIdentity
            | Self::MissingPassword
            | Self::WrongCurrentPassword
            | Self::SamePassword
            | Self::InvalidMetadata
            | Self::Password(_)
            | Self::Body(_)
            | Self::Fields(_)
            | Self::Caller(_) => None,
        }
    }

    // The HTTPException(detail={"error": message}) branch: every explicit condition names itself.
    #[must_use]
    pub fn detail_error(&self) -> Option<String> {
        match self {
            Self::DatabaseNotConnected
            | Self::NotPasswordSession
            | Self::NotUiSession
            | Self::MissingIdentity
            | Self::MissingPassword
            | Self::WrongCurrentPassword
            | Self::SamePassword => Some(self.to_string()),
            Self::InvalidMetadata
            | Self::Password(_)
            | Self::Body(_)
            | Self::Fields(_)
            | Self::Store(_)
            | Self::Caller(_) => None,
        }
    }
}
