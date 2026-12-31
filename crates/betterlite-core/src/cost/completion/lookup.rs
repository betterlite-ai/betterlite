use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::{Arc, PoisonError};

use betterlite_models::catalog::{CatalogError, ModelCatalog};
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
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use futures_util::FutureExt as _;
use serde_json::value::{RawValue, to_raw_value};

pub mod caches;
use self::caches::{LookupCaches, private_store};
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
#[derive(Clone)]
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
    reason = "callers load the shared snapshot before borrowing its catalog for resolution"
)]
pub struct CatalogLookup<Client = NoHfConfig> {
    pub model_cost: Arc<CatalogStore>,
    settings: LookupSettings,
    // loaded once per lookup, so no caller resolves over an empty registry
    registry: JSONProviderRegistry,
    pub(super) hf: HfConfigClient<Client>,
    caches: CatalogDerived<LookupCaches>,
    capacity: i64,
}

// A charge holds this view through prefetch and pricing, even if a reload intervenes.
pub struct LoadedLookup<'call, Client = NoHfConfig> {
    pub lookup: &'call CatalogLookup<Client>,
    pub snapshot: Arc<CatalogSnapshot>,
    pub caches: Arc<LookupCaches>,
}

impl CatalogLookup<NoHfConfig> {
    pub fn new(
        model_cost: &[u8],
        catalog: Arc<ModelCatalog>,
        settings: LookupSettings,
    ) -> Result<Self, LookupError> {
        Ok(Self::live(
            private_store(ModelCostMap::parse(model_cost)?, catalog),
            settings,
        ))
    }

    #[must_use]
    pub fn live(model_cost: Arc<CatalogStore>, settings: LookupSettings) -> Self {
        let registry = JSONProviderRegistry::load();
        Self {
            model_cost,
            settings,
            registry,
            hf: HfConfigClient {
                client: NoHfConfig,
                base_url: HF_CONFIG_BASE_URL.to_owned(),
            },
            caches: CatalogDerived::default(),
            capacity: 0,
        }
    }
}

impl<Client: ModelInfoClient> CatalogLookup<Client> {
    #[must_use]
    pub fn resolution<'call>(
        &'call self,
        snapshot: &'call CatalogSnapshot,
    ) -> ResolutionContext<'call> {
        ResolutionContext {
            catalog: &snapshot.catalog,
            known_model_names: &self.settings.known_model_names,
            custom_providers: &self.settings.custom_providers,
            environment: &self.settings.environment,
            registry: self.registry.clone(),
            policies: self.settings.policies.clone(),
            globals: self.settings.globals.clone(),
        }
    }

    pub async fn prefetch_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
        region_name: Option<&str>,
    ) {
        let view = self.load();
        let resolution = self.resolution(&view.snapshot);
        let Ok(names) = names_for(model, custom_llm_provider, region_name, &view, &resolution)
        else {
            return;
        };
        view.prefetch_with(Cache::Helper, &self.hf, &names.model, &names.provider)
            .await;
    }
    pub fn resolved(&self, model: &str, provider: Option<&str>) -> Option<Box<RawValue>> {
        let view = self.load();
        view.cached_info(model, provider)
            .or_else(|| view.uncached(model, provider))
    }
}
impl<Client: ModelInfoClient> LoadedLookup<'_, Client> {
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
            Cache::Helper => &self.caches.helper,
            Cache::Full | Cache::Tool => &self.caches.full,
        };
        if provider == "huggingface" && !bounded_repo_path(model) {
            return;
        }
        let mut query = HelperQuery {
            model,
            custom_llm_provider: Some(provider),
            api_base: None,
        };
        let resolution = self.lookup.resolution(&self.snapshot);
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

    fn environment<'env>(
        &'env self,
        resolution: &'env ResolutionContext<'env>,
    ) -> MetadataEnvironment<'env> {
        MetadataEnvironment {
            model_cost: &self.snapshot.cost_map.entries,
            vertex: &self.snapshot.cost_map.vertex,
            generalizations: &self.snapshot.catalog.generalizations,
            resolution,
            normalizers: self.lookup.settings.normalizers,
        }
    }
    fn cached_info(&self, model: &str, provider: Option<&str>) -> Option<Box<RawValue>> {
        cached(&self.caches.helper, model, provider)
            .or_else(|| cached(&self.caches.full, model, provider))
    }
    fn uncached(&self, model: &str, provider: Option<&str>) -> Option<Box<RawValue>> {
        let resolution = self.lookup.resolution(&self.snapshot);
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
        let index = &self.caches.keys;
        let mut keys = index.lock().unwrap_or_else(PoisonError::into_inner);
        let result = get_model_info_helper(
            &request,
            &environment,
            &mut keys,
            &NoDynamicMetadata,
            &self.lookup.hf,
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
    pub(crate) fn full_raw(&self, model: &str, provider: Option<&str>) -> Option<Box<RawValue>> {
        if let Some(cached) = cached(&self.caches.full, model, provider) {
            return Some(cached);
        }
        let raw = self.uncached(model, provider)?;
        // Only a completed full fetch may populate the Hugging Face entry, never a synchronous fallback.
        if !inferred_hf(model, provider, &self.lookup.resolution(&self.snapshot)) {
            self.caches.full.remember(model, provider, &raw);
        }
        Some(raw)
    }
    #[must_use]
    pub fn priced(&self, kind: Cache, model: &str, provider: Option<&str>) -> Option<PricedModel> {
        let raw = match kind {
            Cache::Helper if provider == Some("huggingface") => self
                .cached_info(model, provider)
                .or_else(|| self.uncached(model, provider)),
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
        let snapshot = self.model_cost.load();
        serde_json::from_str(snapshot.cost_map.entries.get(key)?.get()).ok()
    }

    fn effective_priced_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        self.load()
            .effective_priced_model(model, custom_llm_provider)
    }
}
