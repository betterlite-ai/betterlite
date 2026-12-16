use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_models::catalog::{CatalogError, ModelCatalog, UnknownFields};
use betterlite_models::fetch_policy::response::FetchResponse;
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::full_model_metadata::{
    HelperQuery, HelperSources, get_model_info_helper_cached,
};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::lemonade_model_metadata::{ModelInfoClient, ModelInfoRequest};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::{
    HF_CONFIG_BASE_URL, HfConfigClient, huggingface_model_info,
};
use betterlite_models::model_metadata_resolution::names::{
    ModelCostMap, ModelCostMapError, NameNormalizers,
};
use betterlite_models::model_metadata_resolution::{
    MetadataEnvironment, MetadataRequest, get_model_info_helper,
};
use betterlite_models::off_peak::schema::OffPeakBlockEntry;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::resolution::inferred::inferred_provider;
use betterlite_models::tiered_pricing::Tier;
use futures_util::FutureExt as _;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::value::{RawValue, to_raw_value};

use crate::cost::call_price::model_names::{bounded_repo_path, names_for};

const CACHE_READ_KEY: &str = "cache_read_input_token_cost";

#[derive(Debug, thiserror::Error)]
pub enum LookupError {
    #[error("model cost map: {0}")]
    Map(#[from] ModelCostMapError),
    #[error("model catalog: {0}")]
    Catalog(#[from] CatalogError),
}

// Catalog-only callers cannot perform HTTP during a synchronous price read.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("cost lookups fetch no Hugging Face config")]
pub struct NoHfConfig;

impl ModelInfoClient for NoHfConfig {
    type Error = Self;

    fn get(
        &self,
        _request: &ModelInfoRequest,
    ) -> impl Future<Output = Result<FetchResponse, Self>> + Send {
        ready(Err(Self))
    }
}

// Every outside value the model-info resolver reads, passed in so a lookup never reads the process environment.
pub struct LookupSettings {
    pub known_model_names: BTreeSet<String>,
    pub custom_providers: BTreeSet<String>,
    pub environment: BTreeMap<String, String>,
    pub registry: JSONProviderRegistry,
    pub policies: ProviderPolicies,
    pub globals: GlobalCredentials,
    pub normalizers: NameNormalizers,
}

// The B193 price map plus the B205 resolver: effective lookups resolve a name, raw lookups read one exact key.
#[expect(
    clippy::partial_pub_fields,
    reason = "the server slot test reads the configured metadata cache limit while the lookup internals stay private"
)]
pub struct CatalogLookup<Client = NoHfConfig> {
    map: ModelCostMap,
    catalog: Arc<ModelCatalog>,
    settings: LookupSettings,
    hf: HfConfigClient<Client>,
    pub cache: ModelInfoCache,
    keys: Mutex<ModelCostKeys>,
}

#[derive(Deserialize)]
struct Tables<'raw> {
    #[serde(borrow, default)]
    tiered_pricing: Option<&'raw RawValue>,
    #[serde(borrow, default)]
    off_peak_pricing: Option<&'raw RawValue>,
}

impl CatalogLookup<NoHfConfig> {
    // the caller passes the parsed catalog, so the server parses the bundled one once for every service that reads it
    pub fn new(
        model_cost: &[u8],
        catalog: Arc<ModelCatalog>,
        settings: LookupSettings,
    ) -> Result<Self, LookupError> {
        Ok(Self {
            map: ModelCostMap::parse(model_cost)?,
            catalog,
            settings,
            hf: HfConfigClient {
                client: NoHfConfig,
                base_url: HF_CONFIG_BASE_URL.to_owned(),
            },
            cache: ModelInfoCache::new(0),
            keys: Mutex::new(ModelCostKeys::default()),
        })
    }

    // The server shares this synchronous lookup with savings, media and model management.
    #[must_use]
    pub fn with_cache(mut self, cache: ModelInfoCache) -> Self {
        self.cache = cache;
        self
    }
}

impl<Client: ModelInfoClient> CatalogLookup<Client> {
    pub fn with_model_info(
        model_cost: &[u8],
        settings: LookupSettings,
        hf: HfConfigClient<Client>,
        cache: ModelInfoCache,
    ) -> Result<Self, LookupError> {
        Ok(Self {
            map: ModelCostMap::parse(model_cost)?,
            catalog: Arc::new(ModelCatalog::parse(model_cost, UnknownFields::Warn)?),
            settings,
            hf,
            cache,
            keys: Mutex::new(ModelCostKeys::default()),
        })
    }

    #[must_use]
    pub fn resolution(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: &self.catalog,
            known_model_names: &self.settings.known_model_names,
            custom_providers: &self.settings.custom_providers,
            environment: &self.settings.environment,
            registry: self.settings.registry.clone(),
            policies: self.settings.policies.clone(),
            globals: self.settings.globals.clone(),
        }
    }

    fn environment<'env>(
        &'env self,
        resolution: &'env ResolutionContext<'env>,
    ) -> MetadataEnvironment<'env> {
        MetadataEnvironment {
            model_cost: &self.map.entries,
            vertex: &self.map.vertex,
            generalizations: &self.catalog.generalizations,
            resolution,
            normalizers: self.settings.normalizers,
        }
    }

    pub async fn prefetch_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
        region_name: Option<&str>,
    ) {
        self.prefetch_with(&self.hf, model, custom_llm_provider, region_name)
            .await;
    }

    pub async fn prefetch_with<Transport>(
        &self,
        hf: &HfConfigClient<Transport>,
        model: &str,
        custom_llm_provider: Option<&str>,
        region_name: Option<&str>,
    ) where
        Transport: ModelInfoClient,
    {
        let resolution = self.resolution();
        let Ok(names) = names_for(model, custom_llm_provider, region_name, self, &resolution)
        else {
            return;
        };
        if names.provider == "huggingface" && !bounded_repo_path(&names.model) {
            return;
        }
        let query = HelperQuery {
            model: &names.model,
            custom_llm_provider: Some(&names.provider),
            api_base: None,
        };
        let sources = HelperSources {
            environment: &self.environment(&resolution),
            dynamic: &NoDynamicMetadata,
            hf,
        };
        let mut keys = ModelCostKeys::default();
        let _result = get_model_info_helper_cached(&query, &sources, &mut keys, &self.cache).await;
    }

    pub fn resolved(&self, model: &str, provider: Option<&str>) -> Option<Box<RawValue>> {
        if let Some(handle) = self.cache.find(model, provider, None) {
            let info = handle.lock().unwrap_or_else(PoisonError::into_inner);
            return to_raw_value(&*info).ok();
        }
        let resolution = self.resolution();
        if !bounded_repo_path(model) && inferred_hf(model, provider, &resolution) {
            return huggingface_model_info(model, None).ok();
        }
        let environment = self.environment(&resolution);
        let request = MetadataRequest {
            model,
            custom_llm_provider: provider,
            api_base: None,
            api_key: None,
        };
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        let result = get_model_info_helper(
            &request,
            &environment,
            &mut keys,
            &NoDynamicMetadata,
            &self.hf,
        )
        .now_or_never();
        drop(keys);
        match result.and_then(Result::ok) {
            Some(value) => Some(value),
            None if inferred_hf(model, provider, &resolution) => {
                huggingface_model_info(model, None).ok()
            }
            None => None,
        }
    }
}

fn inferred_hf(model: &str, provider: Option<&str>, resolution: &ResolutionContext<'_>) -> bool {
    provider == Some("huggingface")
        || (provider.is_none()
            && inferred_provider(model, resolution)
                .is_some_and(|identity| identity.slug() == "huggingface"))
}

impl<Client: ModelInfoClient> PriceLookup for CatalogLookup<Client> {
    fn effective_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        serde_json::from_str(self.resolved(model, custom_llm_provider)?.get()).ok()
    }

    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        serde_json::from_str(self.map.entries.get(key)?.get()).ok()
    }

    fn effective_priced_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        let raw = self.resolved(model, custom_llm_provider)?;
        let record = serde_json::from_str(raw.get()).ok()?;
        let tables: Tables<'_> = serde_json::from_str(raw.get()).ok()?;
        let tiered_pricing = tables
            .tiered_pricing
            .and_then(|tiers| serde_json::from_str::<Vec<Tier>>(tiers.get()).ok())
            .unwrap_or_default();
        let off_peak_pricing = tables
            .off_peak_pricing
            .and_then(|block| serde_json::from_str::<OffPeakBlockEntry>(block.get()).ok())
            .and_then(|entry| entry.as_block().cloned());
        let off_peak_cache_read_present = tables
            .off_peak_pricing
            .and_then(|block| {
                serde_json::from_str::<BTreeMap<String, IgnoredAny>>(block.get()).ok()
            })
            .is_some_and(|block| block.contains_key(CACHE_READ_KEY));
        Some(PricedModel {
            record,
            tiered_pricing,
            off_peak_pricing,
            off_peak_cache_read_present,
        })
    }
}
