use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use tokio::task::JoinError;

#[derive(Debug, thiserror::Error)]
pub enum PassThroughSecretError {
    #[error(transparent)]
    Lookup(#[from] SecretLookupError),
    #[error("the pass-through secret lookup task failed: {0}")]
    Task(#[from] JoinError),
}
