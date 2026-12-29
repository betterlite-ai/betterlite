use std::collections::BTreeMap;
use std::slice;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_model_lists::complete_list::ListingRequest;
use betterlite_auth::auth_model_lists::listing::ListingService;
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::provider_list;
use betterlite_auth::auth_model_lists::wildcard::{DeploymentLookup, WildcardError};
use betterlite_config::types::Config;
use betterlite_models::available_models::cache::{AvailableModelsCache, CacheError};
use betterlite_models::available_models::environment::EnvironmentSnapshot;
use betterlite_models::available_models::listing::{ListingCredentials, ModelListing};
use betterlite_models::available_models::parameters::LiteLlmParams;
use betterlite_models::available_models::{EnumerationRequest, get_valid_models};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::provider_metadata_factory::selection::{ProviderModelMetadata, select};
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_provider::self_hosted_dispatch::error::LemonadeError;
use futures_util::FutureExt as _;
use secrecy::ExposeSecret as _;
use tokio::sync::TryAcquireError;
use tokio::time::Instant;

use crate::model_list::discovery::{Execution, Fetch, Flights, Listing};
use crate::proxy_router::handle::RouterHandle;
use crate::state::shared::Shared;

use self::deployments::{RouterListing, available_parameters};
use self::endpoint::{EndpointCall, ProviderEndpointListing, ollama_catalog};

pub(crate) mod deployments;
mod endpoint;
mod tests;

pub struct Slot {
    pub(crate) service: ListingService,
    router: Arc<RouterHandle>,
    // the one models_by_provider of the process, which the model_info_v1 listing reads too
    pub(crate) sets: Arc<ProviderSets>,
    // the one provider listing of the process, which /model_group/info expands its wildcards through too
    pub(crate) providers: Arc<CatalogModels>,
}
impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let sets = Arc::new(ProviderSets {
            model_cost: Arc::clone(&shared.model_cost),
            listings: CatalogDerived::default(),
        });
        Self {
            service: ListingService::from_config(config),
            router: Arc::clone(&shared.router),
            providers: Arc::new(CatalogModels::from_config(
                config,
                shared,
                Arc::clone(&sets),
            )),
            sets,
        }
    }

    pub fn authorized_models(
        &self,
        request: &ListingRequest<'_>,
    ) -> Result<Vec<String>, WildcardError> {
        let listing = RouterListing::current(&self.router);
        let deployments = listing
            .as_ref()
            .map(|router| -> &dyn DeploymentLookup { router });
        let providers = Listing::from(&self.providers);
        let expand = || {
            self.service
                .authorized_models(request, &providers, deployments)
        };
        let names = expand()?;
        // Inline discovery never waits for a permit or another caller.
        let resolved = providers
            .resolve(Execution::Inline)
            .now_or_never()
            .unwrap_or(Err(WildcardError::Lookup))?;
        if resolved {
            return expand();
        }
        Ok(names)
    }
}

// what one listing reads: add_known_models grows the sets on each swap, and the ollama names come from the map itself
pub(crate) struct ProviderListings {
    sets: ProviderModelSets,
    pub(crate) models_by_provider: BTreeMap<ProviderId, Vec<String>>,
    ollama: Vec<String>,
}

// the store and the listings grown over each snapshot it held; a reader loads once and calls grown_listings through get
pub(crate) struct ProviderSets {
    pub(crate) model_cost: Arc<CatalogStore>,
    pub(crate) listings: CatalogDerived<ProviderListings>,
}

pub(crate) struct CatalogModels {
    sets: Arc<ProviderSets>,
    provider_list: Vec<ProviderId>,
    environment: EnvironmentSnapshot,
    check_provider_endpoint: bool,
    endpoint: ProviderEndpointListing,
    cache: Mutex<AvailableModelsCache>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub(crate) flights: Flights,
}
impl CatalogModels {
    fn from_config(config: &Config, shared: &Shared, sets: Arc<ProviderSets>) -> Self {
        let started = Instant::now();
        let clock: Arc<dyn Fn() -> f64 + Send + Sync> =
            Arc::new(move || started.elapsed().as_secs_f64());
        Self {
            sets,
            provider_list: provider_list(),
            environment: EnvironmentSnapshot::from(&environment_variables(config)),
            check_provider_endpoint: config.sections.available_models.check_provider_endpoint,
            endpoint: ProviderEndpointListing::new(config, shared),
            cache: Mutex::new(AvailableModelsCache::with_clock(Arc::clone(&clock))),
            clock,
            flights: Flights::default(),
        }
    }

    pub(crate) fn fetch(&self, fetch: &Fetch) -> Result<Vec<String>, ListingError> {
        // Another owner may have populated the cache while this caller waited for a worker.
        let provider = fetch.provider;
        let params = &fetch.parameters;
        if let Some(models) = self.lookup(provider, params)? {
            return Ok(models);
        }
        let adapter = select(None, provider).ok_or(ListingError::MissingAdapter)?;
        let credentials = ListingCredentials {
            api_key: params.api_key.as_ref(),
            api_base: params.api_base.as_deref(),
        };
        let endpoint = EndpointCall {
            endpoint: &self.endpoint,
            ollama_catalog: &fetch.listings.ollama,
        };
        let models = endpoint.get_models(&adapter, credentials)?;
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set(provider, Some(params), &models)?;
        Ok(models)
    }

    pub(crate) fn lookup(
        &self,
        provider: ProviderId,
        params: &LiteLlmParams,
    ) -> Result<Option<Vec<String>>, CacheError> {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(Some(provider), Some(params), &self.environment)
    }

    pub(crate) fn models(
        &self,
        provider: Option<&str>,
        parameters: Option<&ModelParameters>,
        queue: &Listing<'_>,
    ) -> Option<Vec<String>> {
        let snapshot = self.sets.model_cost.load();
        let listings = self.sets.listings.get(&snapshot, grown_listings);
        let providers = match provider {
            Some(name) => {
                let known = listings
                    .models_by_provider
                    .keys()
                    .find(|id| id.to_string() == name)?;
                slice::from_ref(known)
            }
            None => self.provider_list.as_slice(),
        };
        let request = EnumerationRequest {
            check_provider_endpoint: self.check_provider_endpoint,
            global_check_provider_endpoint: false,
            custom_llm_provider: provider,
            parameters: parameters.map_or_else(LiteLlmParams::default, available_parameters),
            api_key: None,
            api_base: None,
            provider_list: providers,
            models_by_provider: &listings.models_by_provider,
            environment: &self.environment,
        };
        Some(self.enumerate(request, &listings, queue))
    }

    fn enumerate(
        &self,
        mut request: EnumerationRequest<'_>,
        listings: &Arc<ProviderListings>,
        queue: &Listing<'_>,
    ) -> Vec<String> {
        let mut local = AvailableModelsCache::with_clock(Arc::clone(&self.clock));
        let mut models = Vec::new();
        // Some providers share an adapter. Infer eligibility one id at a time so each gets its own cache entry.
        for provider in request.provider_list {
            request.provider_list = slice::from_ref(provider);
            let cached = CachedEndpoint {
                provider: *provider,
                parameters: &request.parameters,
                listings,
                queue,
            };
            models.extend(get_valid_models(&request, &mut local, &cached).models);
        }
        models
    }
}

// LiteLLM's adopt_model_cost_map calls add_known_models over the sets it already has, so a swap never drops a model
pub(crate) fn grown_listings(
    snapshot: &CatalogSnapshot,
    previous: Option<&ProviderListings>,
) -> ProviderListings {
    let mut sets = previous.map_or_else(ProviderModelSets::default, |kept| kept.sets.clone());
    sets.add_known_models(&snapshot.catalog);
    ProviderListings {
        models_by_provider: sets.by_provider_id(),
        sets,
        ollama: ollama_catalog(&snapshot.catalog),
    }
}

struct CachedEndpoint<'call> {
    provider: ProviderId,
    parameters: &'call LiteLlmParams,
    listings: &'call Arc<ProviderListings>,
    queue: &'call Listing<'call>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ListingError {
    #[error(transparent)]
    Cache(#[from] CacheError),
    #[error(transparent)]
    Endpoint(#[from] LemonadeError),
    #[error(transparent)]
    Key(#[from] serde_json::Error),
    #[error("the provider has no listing adapter")]
    MissingAdapter,
    #[error("provider listing is busy")]
    Busy,
    #[error(transparent)]
    Worker(#[from] TryAcquireError),
}

impl ModelListing for CachedEndpoint<'_> {
    type Error = ListingError;

    fn get_models(
        &self,
        _adapter: &ProviderModelMetadata,
        _credentials: ListingCredentials<'_>,
    ) -> Result<Vec<String>, Self::Error> {
        let fetch = Fetch {
            provider: self.provider,
            parameters: self.parameters.clone(),
            listings: Arc::clone(self.listings),
        };
        let key = fetch.key()?;
        self.queue.record(key, fetch).map_err(ListingError::from)
    }
}

// `environment_variables:` is the proxy's own env source; an unset reference keeps the name only.
fn environment_variables(config: &Config) -> BTreeMap<String, String> {
    config
        .environment_variables
        .iter()
        .map(|(name, value)| {
            let text = value
                .as_ref()
                .map_or_else(String::new, |secret| secret.expose_secret().to_owned());
            (name.clone(), text)
        })
        .collect()
}
