use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_model_lists::complete_list::ListingRequest;
use betterlite_auth::auth_model_lists::listing::ListingService;
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::{ProviderModels, provider_list};
use betterlite_auth::auth_model_lists::wildcard::WildcardError;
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

use crate::state::shared::Shared;

use self::endpoint::{EndpointCall, ProviderEndpointListing, ollama_catalog};

mod endpoint;
mod tests;

pub struct Slot {
    pub(crate) service: ListingService,
    providers: CatalogModels,
}
impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        Self {
            service: ListingService::from_config(config),
            providers: CatalogModels::from_config(config, shared),
        }
    }

    pub fn authorized_models(
        &self,
        request: &ListingRequest<'_>,
    ) -> Result<Vec<String>, WildcardError> {
        self.service
            .authorized_models(request, &self.providers, None)
    }
}

// what one listing reads: add_known_models grows the sets on each swap, and the ollama names come from the map itself
struct ProviderListings {
    sets: ProviderModelSets,
    models_by_provider: BTreeMap<ProviderId, Vec<String>>,
    ollama: Vec<String>,
}

struct CatalogModels {
    model_cost: Arc<CatalogStore>,
    listings: CatalogDerived<ProviderListings>,
    provider_list: Vec<ProviderId>,
    environment: EnvironmentSnapshot,
    check_provider_endpoint: bool,
    endpoint: ProviderEndpointListing,
}
impl CatalogModels {
    fn from_config(config: &Config, shared: &Shared) -> Self {
        Self {
            model_cost: Arc::clone(&shared.model_cost),
            listings: CatalogDerived::default(),
            provider_list: provider_list(),
            environment: EnvironmentSnapshot::from(&environment_variables(config)),
            check_provider_endpoint: config.sections.available_models.check_provider_endpoint,
            endpoint: ProviderEndpointListing::new(config, shared),
        }
    }
}

// LiteLLM's adopt_model_cost_map calls add_known_models over the sets it already has, so a swap never drops a model
fn grown_listings(
    snapshot: &CatalogSnapshot,
    previous: Option<&ProviderListings>,
) -> ProviderListings {
    let mut sets = previous.map_or_else(ProviderModelSets::default, |kept| kept.sets.clone());
    sets.add_known_models(&snapshot.catalog);
    let models_by_provider = sets
        .models_by_provider
        .iter()
        .filter_map(|(name, models)| {
            let provider = name.parse::<ProviderId>().ok()?;
            Some((provider, models.iter().cloned().collect()))
        })
        .collect();
    ProviderListings {
        sets,
        models_by_provider,
        ollama: ollama_catalog(&snapshot.catalog),
    }
}

impl ProviderModels for CatalogModels {
    fn valid_models(
        &self,
        provider: Option<&str>,
        parameters: Option<&ModelParameters>,
    ) -> Option<Vec<String>> {
        let snapshot = self.model_cost.load();
        let listings = self.listings.get(&snapshot, grown_listings);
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
        // the cache lives for one enumeration, so the clock never has to advance for an entry to live
        let mut cache = AvailableModelsCache::with_clock(Arc::new(|| 0.0_f64));
        let enumeration = get_valid_models(&request, &mut cache, &endpoint);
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
