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
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use futures_util::FutureExt as _;
use serde_json::value::{RawValue, to_raw_value};

use crate::cost::call_price::model_names::{bounded_repo_path, inferred_hf, names_for};
use crate::cost::completion::resolver::{MetadataCacheKind as Cache, priced_model};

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
    // loaded once per lookup, so no caller resolves over an empty registry
    registry: JSONProviderRegistry,
    pub(super) hf: HfConfigClient<Client>,
    pub cache: ModelInfoCache,
    pub(super) full_cache: ModelInfoCache,
    keys: Mutex<ModelCostKeys>,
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
            registry: JSONProviderRegistry::load(),
            hf: HfConfigClient {
                client: NoHfConfig,
                base_url: HF_CONFIG_BASE_URL.to_owned(),
            },
            cache: ModelInfoCache::new(0),
            full_cache: ModelInfoCache::new(0),
            keys: Mutex::new(ModelCostKeys::default()),
        })
    }

    // The server shares this synchronous lookup with savings, media and model management.
    #[must_use]
    pub fn with_cache(mut self, cache: ModelInfoCache) -> Self {
        self.full_cache =
            ModelInfoCache::new(i64::try_from(cache.cache_info().maxsize).unwrap_or(i64::MAX));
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
        let full_cache =
            ModelInfoCache::new(i64::try_from(cache.cache_info().maxsize).unwrap_or(i64::MAX));
        Ok(Self {
            map: ModelCostMap::parse(model_cost)?,
            catalog: Arc::new(ModelCatalog::parse(model_cost, UnknownFields::Warn)?),
            settings,
            registry: JSONProviderRegistry::load(),
            hf,
            cache,
            full_cache,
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
            registry: self.registry.clone(),
            policies: self.settings.policies.clone(),
            globals: self.settings.globals.clone(),
        }
    }

    pub(super) fn environment<'env>(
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
        let resolution = self.resolution();
        let Ok(names) = names_for(model, custom_llm_provider, region_name, self, &resolution)
        else {
            return;
        };
        self.prefetch_with(Cache::Helper, &self.hf, &names.model, &names.provider)
            .await;
    }
    pub async fn prefetch_with<Transport>(
        &self,
        kind: Cache,
        hf: &HfConfigClient<Transport>,
        model: &str,
        provider: &str,
    ) where
        Transport: ModelInfoClient,
    {
        let cache = match kind {
            Cache::Helper => &self.cache,
            Cache::Full | Cache::Tool => &self.full_cache,
        };
        if provider == "huggingface" && !bounded_repo_path(model) {
            return;
        }
        let mut query = HelperQuery {
            model,
            custom_llm_provider: Some(provider),
            api_base: None,
        };
        let resolution = self.resolution();
        let environment = self.environment(&resolution);
        let sources = HelperSources {
            environment: &environment,
            dynamic: &NoDynamicMetadata,
            hf,
        };
        let mut keys = ModelCostKeys::default();
        let direct = get_model_info_helper_cached(&query, &sources, &mut keys, cache).await;
        if direct.is_err()
            && matches!(kind, Cache::Tool)
            && model.contains('/')
            && bounded_repo_path(model)
        {
            query.custom_llm_provider = None;
            let _retry = get_model_info_helper_cached(&query, &sources, &mut keys, cache).await;
        }
    }
    pub fn resolved(&self, model: &str, provider: Option<&str>) -> Option<Box<RawValue>> {
        cached(&self.cache, model, provider)
            .or_else(|| cached(&self.full_cache, model, provider))
            .or_else(|| self.uncached(model, provider))
    }
    fn uncached(&self, model: &str, provider: Option<&str>) -> Option<Box<RawValue>> {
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
    pub(super) fn full_raw(&self, model: &str, provider: Option<&str>) -> Option<Box<RawValue>> {
        if let Some(cached) = cached(&self.full_cache, model, provider) {
            return Some(cached);
        }
        let raw = self.uncached(model, provider)?;
        // Only a completed full fetch may populate the Hugging Face entry, never a synchronous fallback.
        if !inferred_hf(model, provider, &self.resolution()) {
            self.full_cache.remember(model, provider, &raw);
        }
        Some(raw)
    }
    pub fn priced(&self, kind: Cache, model: &str, provider: Option<&str>) -> Option<PricedModel> {
        let raw = match kind {
            Cache::Helper if provider == Some("huggingface") => self.resolved(model, provider),
            Cache::Helper | Cache::Full | Cache::Tool => self.full_raw(model, provider),
        }?;
        priced_model(raw.get())
    }
}

fn cached(cache: &ModelInfoCache, model: &str, provider: Option<&str>) -> Option<Box<RawValue>> {
    let handle = cache.find(model, provider, None)?;
    let info = handle.lock().unwrap_or_else(PoisonError::into_inner);
    to_raw_value(&*info).ok()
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
        self.priced(Cache::Helper, model, custom_llm_provider)
    }
}
