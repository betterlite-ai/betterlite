use betterlite_azure::oidc_exchange::OidcExchangeError;
use betterlite_foundry::credentials::error::CredentialsError;
use betterlite_proxy::agent_endpoints::databricks_oauth::error::DatabricksOauthError;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use thiserror::Error;
use tokio::sync::AcquireError;
use tokio::task::JoinError;

// the A2A route answers any of these as -32603 "Internal error: <message>", so each keeps its source's text
#[derive(Debug, Error)]
pub enum BackendAuthError {
    #[error(transparent)]
    Databricks(#[from] DatabricksOauthError),
    #[error(transparent)]
    Entra(#[from] CredentialsError),
    #[error(transparent)]
    Params(#[from] serde_json::Error),
    #[error(transparent)]
    Secret(#[from] SecretLookupError),
    #[error(transparent)]
    EntraTask(#[from] JoinError),
    #[error(transparent)]
    AzureGrants(#[from] OidcExchangeError),
    #[error(transparent)]
    AzureCapacity(#[from] AcquireError),
}
