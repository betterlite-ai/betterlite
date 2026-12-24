use betterlite_config::loader::EnvironmentLookup;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::search::credentials::live::CallCredential;
use betterlite_openai::search::records::SearchResponse;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use super::error::{SearchCallError, SearchFailure, failure};
use super::query::search_query;
use super::{SearchRequest, SearchServices, SearchTransport, asearch};
use crate::api::search_providers::registry::SearchRegistry;
use crate::api::search_providers::registry::call_secrets::CallSecrets;
use crate::api::search_providers::registry::error::SearchConfigError;

mod tests;

// a search whose provider names are read through the secret manager on the call, as get_secret_str reads them
pub struct LiveSearch<'deps> {
    pub secrets: &'deps LiveSecrets,
    pub environment: &'deps dyn EnvironmentLookup,
    pub transport: SearchTransport<'deps>,
}

// asearch over a registry built from this call's reads, so a manager-held key and a changed answer reach the provider
pub async fn asearch_live(
    request: &SearchRequest,
    live: &LiveSearch<'_>,
    log: &mut LogContext<'_, '_>,
) -> Result<SearchResponse, SearchFailure<SearchConfigError>> {
    let provider = &request.search_provider;
    let redactor = log.env.redactor;
    // LiteLLM refuses a query that is not text before any provider name is read
    search_query(&request.query).map_err(|error| {
        failure(
            SearchCallError::<SearchConfigError>::Query(error),
            provider,
            redactor,
        )
    })?;
    let call = CallCredential {
        api_key: request.api_key.as_ref(),
        api_base: request.api_base.as_deref(),
    };
    let environment = CallSecrets::read(provider, &call, live.secrets, live.environment)
        .await
        .map_err(|error| {
            failure(
                SearchCallError::<SearchConfigError>::Secret(error),
                provider,
                redactor,
            )
        })?;
    let registry = SearchRegistry {
        environment: &environment,
    };
    let services = SearchServices {
        lookup: &registry,
        pool: live.transport.pool,
        tls: live.transport.tls,
        proxy: live.transport.proxy,
        core: live.transport.core,
        network_mock: live.transport.network_mock,
    };
    asearch(request, &services, log).await
}
