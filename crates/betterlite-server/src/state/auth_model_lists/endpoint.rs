use std::time::Duration;

use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::model_info::ModelInfoFetchError;
use betterlite_http::proxy::self_hosted_metadata::SelfHostedCredentials;
use betterlite_models::available_models::listing::{ListingCredentials, ModelListing};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::lemonade_model_metadata::{
    DeploymentCredentials, ModelInfoClient as _, ModelInfoRequest,
};
use betterlite_models::provider_metadata_factory::selection::ProviderModelMetadata;
use betterlite_provider::self_hosted_dispatch::error::LemonadeError;
use betterlite_provider::self_hosted_dispatch::lemonade;
use betterlite_provider::self_hosted_dispatch::ollama_models::{
    OllamaModels, TagsRequest, TagsResponse, TagsTransport,
};
use tokio::runtime::Handle;
use tokio::task::block_in_place;

use crate::state::shared::Shared;

// litellm.request_timeout's default, the deadline the module-level client's GET runs under
const LEMONADE_TIMEOUT: Duration = Duration::from_mins(100);
const OLLAMA_PROVIDER: &str = "ollama";
const OLLAMA_PREFIX: &str = "ollama/";

// The provider endpoints the listing asks when check_provider_endpoint is on, over the server's outbound client.
pub(super) struct ProviderEndpointListing {
    client: ProxiedClient,
    credentials: SelfHostedCredentials,
}

// one listing's endpoint calls, with the ollama names of the map that listing read
pub(super) struct EndpointCall<'call> {
    pub(super) endpoint: &'call ProviderEndpointListing,
    pub(super) ollama_catalog: &'call [String],
}

impl ProviderEndpointListing {
    pub(super) fn new(config: &Config, shared: &Shared) -> Self {
        Self {
            client: shared.client.clone(),
            credentials: SelfHostedCredentials::from_config(config),
        }
    }
}

impl EndpointCall<'_> {
    // OllamaModelInfo.get_models over the shared client; a failed tags call falls back to the catalog's list
    fn ollama_models(&self, credentials: ListingCredentials<'_>) -> Vec<String> {
        let transport = ServerHttp(&self.endpoint.client);
        OllamaModels {
            settings: &self.endpoint.credentials.ollama,
            globals: &self.endpoint.credentials.globals,
            catalog: self.ollama_catalog,
            transport: &transport,
        }
        .get_models(credentials.api_base, credentials.api_key)
    }
}

impl ModelListing for EndpointCall<'_> {
    type Error = LemonadeError;

    fn get_models(
        &self,
        adapter: &ProviderModelMetadata,
        credentials: ListingCredentials<'_>,
    ) -> Result<Vec<String>, Self::Error> {
        match adapter {
            ProviderModelMetadata::Ollama => Ok(self.ollama_models(credentials)),
            ProviderModelMetadata::Lemonade(_) => {
                let deployment = DeploymentCredentials {
                    api_base: credentials.api_base,
                    api_key: credentials.api_key,
                };
                // LemonadeChatConfig.get_models is async and ModelListing is synchronous, so the call bridges into the runtime
                block_in_place(|| {
                    Handle::current().block_on(lemonade::get_models(
                        &self.endpoint.client,
                        &self.endpoint.credentials.lemonade,
                        deployment,
                        LEMONADE_TIMEOUT,
                    ))
                })
            }
            ProviderModelMetadata::FireworksAi(_)
            | ProviderModelMetadata::Xai
            | ProviderModelMetadata::AzureAi(_)
            | ProviderModelMetadata::Stateless(_) => Ok(Vec::new()),
        }
    }
}

// litellm.models_by_provider["ollama"] for this server: the catalog's ollama entries, unprefixed so catalog_models() prefixes them back
pub(super) fn ollama_catalog(catalog: &ModelCatalog) -> Vec<String> {
    let mut names: Vec<String> = catalog
        .lookup
        .keys()
        .filter(|name| {
            catalog
                .metadata(name.as_str())
                .is_some_and(|metadata| metadata.provider == OLLAMA_PROVIDER)
        })
        .map(|name| {
            name.strip_prefix(OLLAMA_PREFIX)
                .unwrap_or(name.as_str())
                .to_owned()
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

// The tags listing's GET over the server's outbound client, over the shared metadata GET.
struct ServerHttp<'client>(&'client ProxiedClient);

impl TagsTransport for ServerHttp<'_> {
    type Error = ModelInfoFetchError;

    fn get_tags(&self, request: &TagsRequest) -> Result<TagsResponse, Self::Error> {
        let metadata = ModelInfoRequest {
            url: request.url.clone(),
            headers: request.headers.clone(),
            timeout: request.timeout,
        };
        let response = block_in_place(|| Handle::current().block_on(self.0.get(&metadata)))?;
        Ok(TagsResponse {
            status: response.status,
            body: response.body,
        })
    }
}
