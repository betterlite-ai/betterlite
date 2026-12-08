use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::{ProviderModels, provider_list};
use betterlite_models::available_models::cache::AvailableModelsCache;
use betterlite_models::available_models::environment::EnvironmentSnapshot;
use betterlite_models::available_models::listing::{ListingCredentials, ModelListing};
use betterlite_models::available_models::parameters::LiteLlmParams;
use betterlite_models::available_models::{EnumerationRequest, get_valid_models};
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::provider_metadata_factory::selection::ProviderModelMetadata;
use betterlite_models::provider_model_sets::ProviderModelSets;

// The provider catalogue wildcards and infer_model_from_keys expand through, over the bundled cost map.
pub struct CatalogProviders {
    models_by_provider: BTreeMap<ProviderId, Vec<String>>,
    provider_list: Vec<ProviderId>,
    environment: EnvironmentSnapshot,
}

struct NoEndpoint;

impl ModelListing for NoEndpoint {
    type Error = Infallible;

    // the enumeration request keeps check_provider_endpoint off, so no test or call reaches this body
    #[cfg_attr(test, mutants::skip)]
    fn get_models(
        &self,
        _adapter: &ProviderModelMetadata,
        _credentials: ListingCredentials<'_>,
    ) -> Result<Vec<String>, Self::Error> {
        Ok(Vec::new())
    }
}

impl CatalogProviders {
    // The proxy's own environment is empty here; the bundled cost map answers every provider list.
    #[must_use]
    pub fn bundled() -> Self {
        let catalog = BundledCatalog::default().get();
        let mut sets = ProviderModelSets::default();
        sets.add_known_models(&catalog);
        Self {
            models_by_provider: sets
                .models_by_provider
                .iter()
                .filter_map(|(name, models)| {
                    let provider = name.parse::<ProviderId>().ok()?;
                    Some((provider, models.iter().cloned().collect()))
                })
                .collect(),
            provider_list: provider_list(),
            environment: EnvironmentSnapshot::from(&BTreeMap::new()),
        }
    }
}

impl ProviderModels for CatalogProviders {
    fn valid_models(
        &self,
        provider: Option<&str>,
        _parameters: Option<&ModelParameters>,
    ) -> Option<Vec<String>> {
        if let Some(requested) = provider
            && !self
                .models_by_provider
                .keys()
                .any(|known| known.to_string() == requested)
        {
            return None;
        }
        let request = EnumerationRequest {
            check_provider_endpoint: false,
            global_check_provider_endpoint: false,
            custom_llm_provider: provider,
            parameters: LiteLlmParams::default(),
            api_key: None,
            api_base: None,
            provider_list: &self.provider_list,
            models_by_provider: &self.models_by_provider,
            environment: &self.environment,
        };
        let mut cache = AvailableModelsCache::with_clock(Arc::new(|| 0.0_f64));
        Some(get_valid_models(&request, &mut cache, &NoEndpoint).models)
    }
}
