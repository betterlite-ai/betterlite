use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, TryLockError};
use std::time::Instant;

use betterlite_auth::auth_model_lists::complete_list::ListingRequest;
use betterlite_auth::auth_model_lists::listing::ListingService;
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::{ProviderModels, provider_list};
use betterlite_auth::auth_model_lists::wildcard::{DeploymentLookup, WildcardError};
use betterlite_config::types::Config;
use betterlite_models::available_models::cache::AvailableModelsCache;
use betterlite_models::available_models::environment::EnvironmentSnapshot;
use betterlite_models::available_models::parameters::LiteLlmParams;
use betterlite_models::available_models::{EnumerationRequest, get_valid_models};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::block_in_place;

use crate::proxy_router::handle::RouterHandle;
use crate::state::shared::Shared;

use self::deployments::RouterListing;
use self::endpoint::{EndpointCall, ProviderEndpointListing, ollama_catalog};

pub(crate) mod deployments;
mod endpoint;
mod tests;

pub struct Slot {
    pub(crate) service: ListingService,
    // the one models_by_provider of the process, which the model_info_v1 listing reads too
    pub(crate) sets: Arc<ProviderSets>,
    // the one provider catalogue a wildcard or infer_model_from_keys expands through, for /v1/models and /model_group/info alike
    pub(crate) providers: Arc<CatalogModels>,
    // the router whose deployment rows a wildcard expands over, read per listing since a reload swaps it
    router: Arc<RouterHandle>,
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
            providers: Arc::new(CatalogModels::from_config(
                config,
                shared,
                Arc::clone(&sets),
            )),
            sets,
            router: Arc::clone(&shared.router),
        }
    }

    pub fn authorized_models(
        &self,
        request: &ListingRequest<'_>,
    ) -> Result<Vec<String>, WildcardError> {
        let router = self.router.get();
        let listing = router
            .as_deref()
            .map(|found| RouterListing { router: found });
        let deployments = listing
            .as_ref()
            .map(|found| -> &dyn DeploymentLookup { found });
        self.service
            .authorized_models(request, &*self.providers, deployments)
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
    // LiteLLM's module-level _model_cache: each server's list is asked once per entry, across listings
    cache: Mutex<AvailableModelsCache>,
}
impl CatalogModels {
    fn from_config(config: &Config, shared: &Shared, sets: Arc<ProviderSets>) -> Self {
        let started = Instant::now();
        Self {
            sets,
            provider_list: provider_list(),
            environment: EnvironmentSnapshot::from(&environment_variables(config)),
            check_provider_endpoint: config.sections.available_models.check_provider_endpoint,
            endpoint: ProviderEndpointListing::new(config, shared),
            cache: Mutex::new(AvailableModelsCache::with_clock(Arc::new(move || {
                started.elapsed().as_secs_f64()
            }))),
        }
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

impl ProviderModels for CatalogModels {
    fn valid_models(
        &self,
        provider: Option<&str>,
        parameters: Option<&ModelParameters>,
    ) -> Option<Vec<String>> {
        let snapshot = self.sets.model_cost.load();
        let listings = self.sets.listings.get(&snapshot, grown_listings);
        if let Some(requested) = provider
            && !listings
                .models_by_provider
                .keys()
                .any(|known| known.to_string() == requested)
        {
            return None;
        }
        let request = EnumerationRequest {
            check_provider_endpoint: self.check_provider_endpoint,
            global_check_provider_endpoint: false,
            custom_llm_provider: provider,
            parameters: parameters.map_or_else(LiteLlmParams::default, available_parameters),
            api_key: None,
            api_base: None,
            provider_list: &self.provider_list,
            models_by_provider: &listings.models_by_provider,
            environment: &self.environment,
        };
        let endpoint = EndpointCall {
            endpoint: &self.endpoint,
            ollama_catalog: &listings.ollama,
        };
        let attempt = self.cache.try_lock();
        let mut cache = match attempt {
            Ok(free) => free,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            // another listing holds it across its endpoint GET, so wait with this worker's core handed to another thread
            Err(TryLockError::WouldBlock) => {
                block_in_place(|| self.cache.lock().unwrap_or_else(PoisonError::into_inner))
            }
        };
        let enumeration = get_valid_models(&request, &mut cache, &endpoint);
        drop(cache);
        Some(enumeration.models)
    }
}
fn available_parameters(parameters: &ModelParameters) -> LiteLlmParams {
    LiteLlmParams {
        model: parameters.model().to_owned(),
        api_key: parameters.text("api_key").map(SecretString::from),
        api_base: parameters.text("api_base").map(str::to_owned),
        api_version: parameters.text("api_version").map(str::to_owned),
        custom_llm_provider: parameters
            .text("custom_llm_provider")
            .and_then(|provider| provider.parse().ok()),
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
