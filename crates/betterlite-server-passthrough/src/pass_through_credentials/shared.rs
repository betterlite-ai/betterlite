use std::sync::{Arc, PoisonError, RwLock};

use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;

use super::{PassthroughEndpointRouter, deployment_api_key, key_or_environment};

// LiteLLM keeps one router per process that the config load and the Vertex writes change, so every family reads it through this lock
pub struct SharedEndpointRouter {
    pub router: Arc<RwLock<PassthroughEndpointRouter>>,
    // the router's own live secrets, held outside the lock so a secret read never waits on a writer
    pub secrets: LiveSecrets,
}

impl SharedEndpointRouter {
    // the deployment read holds the lock and the secret read awaits after it is released
    pub async fn get_credentials(
        &self,
        custom_llm_provider: &str,
        region_name: Option<&str>,
    ) -> Result<Option<SecretString>, SecretLookupError> {
        let api_key = {
            let reader = self.router.read().unwrap_or_else(PoisonError::into_inner);
            deployment_api_key(
                &reader.deployments,
                &reader.resolve_provider,
                &reader.credentials,
                custom_llm_provider,
                region_name,
            )
        };
        key_or_environment(api_key, &self.secrets, custom_llm_provider).await
    }
}

impl From<PassthroughEndpointRouter> for SharedEndpointRouter {
    fn from(router: PassthroughEndpointRouter) -> Self {
        let secrets = router.secrets.clone();
        Self {
            router: Arc::new(RwLock::new(router)),
            secrets,
        }
    }
}
