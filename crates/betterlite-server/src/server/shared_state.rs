use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_bedrock::credentials::chain::{AwsCredentialChain, ChainError};
use betterlite_config::loader::startup::process_environment;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::ports::OidcTokenCache;

use crate::jobs::ptu::attribution::NoOidc;
use crate::state::shared::Shared;

// the one AWS credential chain the process shares; the same environment-only lookup the CLI writer uses
pub(crate) fn shared(
    bundled_catalog: Arc<ModelCatalog>,
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
) -> Result<Shared, ChainError> {
    let secrets = SecretLookup {
        manager: None,
        oidc_http: Arc::new(NoOidc),
        azure_tokens: Arc::new(NoOidc),
        clock: Arc::new(NoOidc),
        oidc_cache: OidcTokenCache::default(),
    };
    let aws_credentials =
        AwsCredentialChain::from_environment(environment, &client, Arc::new(secrets))?;
    Ok(Shared {
        bundled_catalog,
        client,
        aws_credentials,
    })
}

// tests hand shared their own map, so only the server root reads the process environment
pub(crate) fn shared_from_process(executor: &ChatExecutor) -> Result<Arc<Shared>, ChainError> {
    Ok(Arc::new(shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        process_environment(),
    )?))
}
