use std::future::Future;
use std::time::Duration;

use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::available_models::listing::{ListingCredentials, ModelListing};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::fetch_policy::response::FetchResponse;
use betterlite_models::lemonade_model_metadata::{
    DeploymentCredentials, LemonadeCredentials, ModelInfoClient, ModelInfoRequest,
};
use betterlite_models::ollama_model_metadata::{LiteLlmGlobals, OllamaSettings};
use betterlite_models::provider_metadata_factory::selection::ProviderModelMetadata;
use betterlite_provider::self_hosted_dispatch::error::LemonadeError;
use betterlite_provider::self_hosted_dispatch::lemonade;
use betterlite_provider::self_hosted_dispatch::ollama_models::{
    OllamaModels, TagsRequest, TagsResponse, TagsTransport,
};
use http::header::{HeaderName, HeaderValue, InvalidHeaderName, InvalidHeaderValue};
use http::{HeaderMap, Method};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;
use tokio::task::block_in_place;
use url::Url;

use crate::state::shared::Shared;

const LEMONADE_API_BASE: &str = "LEMONADE_API_BASE";
// litellm.request_timeout's default, the deadline the module-level client's GET runs under
const LEMONADE_TIMEOUT: Duration = Duration::from_mins(100);
const OLLAMA_PROVIDER: &str = "ollama";
const OLLAMA_PREFIX: &str = "ollama/";

// The provider endpoints the listing asks when check_provider_endpoint is on, over the server's outbound client.
pub(super) struct ProviderEndpointListing {
    client: ProxiedClient,
    ollama: OllamaSettings,
    globals: LiteLlmGlobals,
    lemonade: LemonadeCredentials,
    ollama_catalog: Vec<String>,
}

impl ProviderEndpointListing {
    pub(super) fn new(config: &Config, shared: &Shared) -> Self {
        let settings = &config.sections.self_hosted_dispatch;
        let lemonade_api_base = shared
            .environment
            .get(LEMONADE_API_BASE)
            .filter(|base| !base.is_empty())
            .cloned();
        Self {
            client: shared.client.clone(),
            ollama: OllamaSettings {
                api_key: settings.ollama_api_key.clone(),
                api_base: settings.ollama_api_base.clone(),
            },
            // litellm.openai_key stays out of the chain so the OpenAI key never reaches an Ollama server
            globals: LiteLlmGlobals {
                api_key: settings.api_key.clone(),
                openai_key: None,
                secret_manager_api_key: None,
            },
            lemonade: LemonadeCredentials {
                api_base: lemonade_api_base,
                api_key: settings.lemonade_api_key.clone(),
                lemonade_key: settings.lemonade_key.clone(),
            },
            ollama_catalog: ollama_catalog(&shared.bundled_catalog),
        }
    }

    // OllamaModelInfo.get_models over the shared client; a failed tags call falls back to the catalog's list
    fn ollama_models(&self, credentials: ListingCredentials<'_>) -> Vec<String> {
        let transport = ServerHttp(&self.client);
        OllamaModels {
            settings: &self.ollama,
            globals: &self.globals,
            catalog: &self.ollama_catalog,
            transport: &transport,
        }
        .get_models(credentials.api_base, credentials.api_key)
    }

    // LemonadeChatConfig.get_models is async and ModelListing is synchronous, so the call bridges into the runtime
    fn lemonade_models(
        &self,
        credentials: ListingCredentials<'_>,
    ) -> Result<Vec<String>, LemonadeError> {
        let transport = ServerHttp(&self.client);
        let deployment = DeploymentCredentials {
            api_base: credentials.api_base,
            api_key: credentials.api_key,
        };
        block_in_place(|| {
            Handle::current().block_on(lemonade::get_models(
                &transport,
                &self.lemonade,
                deployment,
                LEMONADE_TIMEOUT,
            ))
        })
    }
}

impl ModelListing for ProviderEndpointListing {
    type Error = LemonadeError;

    fn get_models(
        &self,
        adapter: &ProviderModelMetadata,
        credentials: ListingCredentials<'_>,
    ) -> Result<Vec<String>, Self::Error> {
        match adapter {
            ProviderModelMetadata::Ollama => Ok(self.ollama_models(credentials)),
            ProviderModelMetadata::Lemonade(_) => self.lemonade_models(credentials),
            ProviderModelMetadata::FireworksAi(_)
            | ProviderModelMetadata::Xai
            | ProviderModelMetadata::AzureAi(_)
            | ProviderModelMetadata::Stateless(_) => Ok(Vec::new()),
        }
    }
}

// litellm.models_by_provider["ollama"] for this server: the catalog's ollama entries, unprefixed so catalog_models() prefixes them back
fn ollama_catalog(catalog: &ModelCatalog) -> Vec<String> {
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

// The listing's own GETs over the server's outbound client, one trait per provider config.
struct ServerHttp<'client>(&'client ProxiedClient);

impl ServerHttp<'_> {
    async fn fetch(
        &self,
        url: &str,
        headers: HeaderMap,
        deadline: Duration,
    ) -> Result<FetchResponse, TransportFailure> {
        let target = Url::parse(url).map_err(|source| TransportFailure::Url {
            url: url.to_owned(),
            source,
        })?;
        let request = OutboundRequest {
            method: Method::GET,
            url: target,
            query: Vec::new(),
            headers,
            body: RequestBody::Empty,
            deadline,
        };
        let response = self.0.send_following(request).await?;
        let buffered = response.buffered(self.0.limits.body_bytes).await?;
        Ok(fetch_response(buffered))
    }
}

impl TagsTransport for ServerHttp<'_> {
    type Error = TransportFailure;

    fn get_tags(&self, request: &TagsRequest) -> Result<TagsResponse, Self::Error> {
        let headers = header_map(&request.headers)?;
        let url = request.url.clone();
        let deadline = request.timeout;
        let response =
            block_in_place(|| Handle::current().block_on(self.fetch(&url, headers, deadline)))?;
        Ok(TagsResponse {
            status: response.status,
            body: response.body,
        })
    }
}

impl ModelInfoClient for ServerHttp<'_> {
    type Error = TransportFailure;

    fn get(
        &self,
        request: &ModelInfoRequest,
    ) -> impl Future<Output = Result<FetchResponse, TransportFailure>> + Send {
        let parsed_headers = header_map(&request.headers);
        let url = request.url.clone();
        let deadline = request.timeout;
        async move {
            let headers = parsed_headers?;
            self.fetch(&url, headers, deadline).await
        }
    }
}

fn header_map(entries: &[(&'static str, SecretString)]) -> Result<HeaderMap, TransportFailure> {
    let mut headers = HeaderMap::new();
    for (name, value) in entries {
        let mut encoded = HeaderValue::from_str(value.expose_secret())
            .map_err(|source| TransportFailure::Header { name, source })?;
        encoded.set_sensitive(true);
        let parsed_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|source| TransportFailure::HeaderName { name, source })?;
        headers.insert(parsed_name, encoded);
    }
    Ok(headers)
}

fn fetch_response(response: UpstreamResponse) -> FetchResponse {
    let headers = response
        .headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect();
    FetchResponse::new(response.status, headers, response.body)
}

// The listing transports' failures; the tags call logs a failed one and the Lemonade call reports it.
#[derive(Debug, thiserror::Error)]
pub(super) enum TransportFailure {
    #[error("the {url} is not a URL: {source}")]
    Url {
        url: String,
        #[source]
        source: url::ParseError,
    },
    #[error("the {name} request header holds a character a header cannot carry")]
    Header {
        name: &'static str,
        #[source]
        source: InvalidHeaderValue,
    },
    #[error("the {name} request header name is invalid")]
    HeaderName {
        name: &'static str,
        #[source]
        source: InvalidHeaderName,
    },
    #[error("the listing request failed: {0}")]
    Transport(#[from] TransportError),
}
