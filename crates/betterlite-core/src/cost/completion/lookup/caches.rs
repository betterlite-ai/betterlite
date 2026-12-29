use serde_json::value::{RawValue, to_raw_value};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::lemonade_model_metadata::ModelInfoClient;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};

use super::{CatalogLookup, LoadedLookup, LookupError, LookupSettings};
use crate::cost::completion::resolver::MetadataCacheKind as Cache;

pub struct LookupCaches {
    pub helper: ModelInfoCache,
    pub full: ModelInfoCache,
    pub keys: Mutex<ModelCostKeys>,
}

impl<Client> CatalogLookup<Client> {
    pub fn with_model_info(
        model_cost: &[u8],
        settings: LookupSettings,
        hf: HfConfigClient<Client>,
        cache: ModelInfoCache,
    ) -> Result<Self, LookupError> {
        let map = ModelCostMap::parse(model_cost)?;
        let catalog = ModelCatalog::parse(model_cost, UnknownFields::Warn)?;
        Ok(Self {
            model_cost: private_store(map, Arc::new(catalog)),
            settings,
            registry: JSONProviderRegistry::load(),
            hf,
            caches: CatalogDerived::default(),
            capacity: 0,
        }
        .with_cache(cache))
    }

    #[must_use]
    pub fn with_cache(mut self, cache: ModelInfoCache) -> Self {
        let snapshot = self.model_cost.load();
        self.capacity = i64::try_from(cache.cache_info().maxsize).unwrap_or(i64::MAX);
        self.caches = CatalogDerived::default();
        let _initial = self.caches.get(&snapshot, |_, _| LookupCaches {
            helper: cache,
            full: ModelInfoCache::new(self.capacity),
            keys: Mutex::default(),
        });
        self
    }

    #[must_use]
    pub fn load(&self) -> LoadedLookup<'_, Client> {
        let snapshot = self.model_cost.load();
        let caches = self.caches.get(&snapshot, |_, _| LookupCaches {
            helper: ModelInfoCache::new(self.capacity),
            full: ModelInfoCache::new(self.capacity),
            keys: Mutex::default(),
        });
        LoadedLookup {
            lookup: self,
            snapshot,
            caches,
        }
    }
}

pub(super) fn private_store(map: ModelCostMap, catalog: Arc<ModelCatalog>) -> Arc<CatalogStore> {
    let snapshot = CatalogSnapshot {
        cost_map: Arc::new(map),
        catalog,
        provenance: CatalogProvenance::default(),
    };
    Arc::new(CatalogStore::from(Arc::new(snapshot)))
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
            .priced(Cache::Helper, model, custom_llm_provider)
    }
}

pub(super) fn cached(
    cache: &ModelInfoCache,
    model: &str,
    provider: Option<&str>,
) -> Option<Box<RawValue>> {
    let handle = cache.find(model, provider, None)?;
    let info = handle.lock().unwrap_or_else(PoisonError::into_inner);
    to_raw_value(&*info).ok()
}
