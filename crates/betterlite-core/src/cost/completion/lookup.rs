use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::{Arc, Mutex};

use betterlite_models::catalog::{CatalogError, ModelCatalog, UnknownFields};
use betterlite_models::fetch_policy::response::FetchResponse;
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::full_model_metadata::{
    HelperQuery, HelperSources, get_model_info_helper_cached,
};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::lemonade_model_metadata::{ModelInfoClient, ModelInfoRequest};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::MetadataEnvironment;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::{
    ModelCostMap, ModelCostMapError, NameNormalizers,
};
use betterlite_models::price_lookup::PricedModel;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use serde_json::value::RawValue;

use self::caches::{LookupCaches, cached, uncached};
use crate::cost::call_price::model_names::{bounded_repo_path, inferred_hf, names_for};
use crate::cost::completion::resolver::{MetadataCacheKind as Cache, priced_model};

pub mod caches;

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

// The B193 price map plus the B205 resolver over one store: each call reads the snapshot it loads, effective lookups resolve a name, raw lookups read one exact key.
#[expect(
    clippy::partial_pub_fields,
    reason = "callers load the store the lookup reads while the resolver internals stay private"
)]
pub struct CatalogLookup<Client = NoHfConfig> {
    pub model_cost: Arc<CatalogStore>,
    settings: LookupSettings,
    // loaded once per lookup, so no caller resolves over an empty registry
    registry: JSONProviderRegistry,
    pub(super) hf: HfConfigClient<Client>,
    // the caches of the loaded map, rebuilt empty at cache_size after a swap
    derived: CatalogDerived<LookupCaches>,
    cache_size: i64,
}

impl CatalogLookup<NoHfConfig> {
    // the server's lookup over its live store, so a reloaded price reaches the next call
    #[must_use]
    pub fn live(model_cost: Arc<CatalogStore>, settings: LookupSettings) -> Self {
        Self {
            model_cost,
            settings,
            registry: JSONProviderRegistry::load(),
            hf: HfConfigClient {
                client: NoHfConfig,
                base_url: HF_CONFIG_BASE_URL.to_owned(),
            },
            derived: CatalogDerived::default(),
            cache_size: 0,
        }
    }

    // a private store no reload swaps, for the SDK, the oracle helpers and the proxy router's own registry
    pub fn new(
        model_cost: &[u8],
        catalog: Arc<ModelCatalog>,
        settings: LookupSettings,
    ) -> Result<Self, LookupError> {
        let snapshot = CatalogSnapshot {
            catalog,
            cost_map: Arc::new(ModelCostMap::parse(model_cost)?),
            provenance: CatalogProvenance::default(),
        };
        Ok(Self::live(
            Arc::new(CatalogStore::from(Arc::new(snapshot))),
            settings,
        ))
    }
}
impl<Client: ModelInfoClient> CatalogLookup<Client> {
    pub fn with_model_info(
        model_cost: &[u8],
        settings: LookupSettings,
        hf: HfConfigClient<Client>,
        cache: ModelInfoCache,
    ) -> Result<Self, LookupError> {
        let cost_map = ModelCostMap::parse(model_cost)?;
        let snapshot = CatalogSnapshot {
            catalog: Arc::new(ModelCatalog::parse(model_cost, UnknownFields::Warn)?),
            cost_map: Arc::new(cost_map),
            provenance: CatalogProvenance::default(),
        };
        let lookup = Self {
            model_cost: Arc::new(CatalogStore::from(Arc::new(snapshot))),
            settings,
            registry: JSONProviderRegistry::load(),
            hf,
            derived: CatalogDerived::default(),
            cache_size: 0,
        };
        Ok(lookup.with_cache(cache))
    }

    // The server shares this synchronous lookup with savings, media and model management; every rebuilt cache keeps this size.
    #[must_use]
    pub fn with_cache(mut self, cache: ModelInfoCache) -> Self {
        let size = i64::try_from(cache.cache_info().maxsize).unwrap_or(i64::MAX);
        self.cache_size = size;
        self.derived = CatalogDerived::default();
        let loaded = self.model_cost.load();
        let _seeded = self
            .derived
            .get(&loaded, |_snapshot, _previous| LookupCaches {
                cache,
                full_cache: ModelInfoCache::new(size),
                keys: Mutex::new(ModelCostKeys::default()),
            });
        self
    }

    // the caches of the loaded map: kept while it stays, empty at the configured size once a swap replaced it
    #[must_use]
    pub fn caches(&self, snapshot: &Arc<CatalogSnapshot>) -> Arc<LookupCaches> {
        self.derived
            .get(snapshot, |_loaded, _previous| LookupCaches {
                cache: ModelInfoCache::new(self.cache_size),
                full_cache: ModelInfoCache::new(self.cache_size),
                keys: Mutex::new(ModelCostKeys::default()),
            })
    }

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

    pub(super) fn environment<'env>(
        &'env self,
        snapshot: &'env CatalogSnapshot,
        resolution: &'env ResolutionContext<'env>,
    ) -> MetadataEnvironment<'env> {
        MetadataEnvironment {
            model_cost: &snapshot.cost_map.entries,
            vertex: &snapshot.cost_map.vertex,
            generalizations: &snapshot.catalog.generalizations,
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
        let loaded = self.model_cost.load();
        let resolution = self.resolution(&loaded);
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
        let loaded = self.model_cost.load();
        let caches = self.caches(&loaded);
        let cache = match kind {
            Cache::Helper => &caches.cache,
            Cache::Full | Cache::Tool => &caches.full_cache,
        };
        if provider == "huggingface" && !bounded_repo_path(model) {
            return;
        }
        let mut query = HelperQuery {
            model,
            custom_llm_provider: Some(provider),
            api_base: None,
        };
        let resolution = self.resolution(&loaded);
        let environment = self.environment(&loaded, &resolution);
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
        let loaded = self.model_cost.load();
        let caches = self.caches(&loaded);
        cached(&caches.cache, model, provider)
            .or_else(|| cached(&caches.full_cache, model, provider))
            .or_else(|| uncached(self, &loaded, &caches, model, provider))
    }
    pub(crate) fn full_raw(&self, model: &str, provider: Option<&str>) -> Option<Box<RawValue>> {
        let loaded = self.model_cost.load();
        let caches = self.caches(&loaded);
        if let Some(found) = cached(&caches.full_cache, model, provider) {
            return Some(found);
        }
        let raw = uncached(self, &loaded, &caches, model, provider)?;
        // Only a completed full fetch may populate the Hugging Face entry, never a synchronous fallback.
        if !inferred_hf(model, provider, &self.resolution(&loaded)) {
            caches.full_cache.remember(model, provider, &raw);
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
