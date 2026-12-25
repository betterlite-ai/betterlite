use crate::auth_errors::conversion::AuthFailure;
use crate::auth_identity::errors::AuthError as IdentityError;
use crate::auth_key_lookup::error::KeyLookupError;
use crate::resolved_key::auth::AuthError;

#[derive(Debug, thiserror::Error)]
pub enum IdentityStoreError {
    #[error(transparent)]
    KeyLookup(#[from] KeyLookupError),
    #[error(transparent)]
    Cache(#[from] AuthError),
    #[error("Principal carries no source key; it was not produced by IdentityStore.resolve")]
    PrincipalMissingSourceKey,
    #[error("the identity store is missing required ports: {ports}")]
    MissingPorts { ports: String },
}

impl IdentityStoreError {
    // B757's translation: the key lookup's own envelope, then the generic 401 an ordinary failure becomes.
    #[must_use]
    pub fn failure(&self) -> AuthFailure {
        match self {
            Self::KeyLookup(error) => error.failure(),
            Self::Cache(error) => AuthFailure::Other {
                message: error.to_string(),
                param: None,
            },
            Self::PrincipalMissingSourceKey | Self::MissingPorts { .. } => AuthFailure::Other {
                message: self.to_string(),
                param: None,
            },
        }
    }
}

// store.py's own errors keep their names for callers that branch on them, such as Lens's validate_key
impl From<IdentityStoreError> for IdentityError {
    fn from(error: IdentityStoreError) -> Self {
        match error {
            IdentityStoreError::KeyLookup(KeyLookupError::NoDatabase) => Self::NoDatabaseConnection,
            IdentityStoreError::KeyLookup(KeyLookupError::NotInCache { key }) => {
                Self::KeyNotInCache { hashed_token: key }
            }
            IdentityStoreError::KeyLookup(KeyLookupError::MissingKey { key }) => {
                Self::KeyNotFound { hashed_token: key }
            }
            IdentityStoreError::PrincipalMissingSourceKey => Self::PrincipalMissingSourceKey,
            failure @ (IdentityStoreError::KeyLookup(
                KeyLookupError::Read(_)
                | KeyLookupError::Lookup(_)
                | KeyLookupError::Row(_)
                | KeyLookupError::NotAnObject
                | KeyLookupError::Json(_)
                | KeyLookupError::Permission(_)
                | KeyLookupError::CacheWrite(_),
            )
            | IdentityStoreError::Cache(_)
            | IdentityStoreError::MissingPorts { .. }) => Self::Resolution(Box::new(failure)),
        }
    }
}
