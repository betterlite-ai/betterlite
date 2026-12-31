use std::collections::BTreeMap;
use std::io;

use async_trait::async_trait;
use betterlite_provider::billing::OPENAI_ADMIN_KEY_ENV_VAR;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use secrecy::SecretString;
use tokio::sync::AcquireError;
use tokio::sync::oneshot::error::RecvError;
use tokio::time::error::Elapsed;

#[derive(Debug, thiserror::Error)]
pub enum BillingCredentialError {
    #[error(transparent)]
    Lookup(#[from] SecretLookupError),
    #[error("the billing credential lookup timed out")]
    TimedOut(#[from] Elapsed),
    #[error("the billing credential worker pool is closed")]
    Closed(#[source] AcquireError),
    #[error("the billing credential worker could not start")]
    Start(#[source] io::Error),
    #[error("the billing credential worker exited without a result")]
    MissingResult(#[source] RecvError),
    #[error("the spend runtime cannot resolve billing credentials")]
    Unavailable,
}

// get_secret_str of the source: the configured secret manager first, then the environment.
#[async_trait]
pub trait BillingCredentials: Send + Sync {
    async fn admin_key(&self) -> Result<Option<SecretString>, BillingCredentialError>;

    // Scheduled checks have already resolved the key before constructing the job.
    async fn resolve(&self) -> Result<Option<SecretString>, BillingCredentialError> {
        self.admin_key().await
    }
}

pub struct SecretBillingCredentials<'env> {
    pub lookup: &'env SecretLookup,
    pub environment: &'env BTreeMap<String, String>,
}

#[async_trait]
impl BillingCredentials for SecretBillingCredentials<'_> {
    async fn admin_key(&self) -> Result<Option<SecretString>, BillingCredentialError> {
        let key = self
            .lookup
            .get_secret_str(self.environment, OPENAI_ADMIN_KEY_ENV_VAR, None)
            .await?;
        Ok(key)
    }
}
