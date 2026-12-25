use std::sync::{Arc, Mutex, PoisonError};

use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::lemonade_model_metadata::ModelInfoClient;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::price_lookup::PricedModel;
use betterlite_models::source::CatalogSnapshot;
use betterlite_models::source::derived::CatalogDerived;
use serde_json::value::{RawValue, to_raw_value};

use super::CatalogLookup;
use crate::cost::call_price::model_names::inferred_hf;
use crate::cost::completion::resolver::{MetadataCacheKind as Cache, priced_model};

// the model info caches and the lowercase key map one loaded cost map fills; a swap starts a fresh set, LiteLLM's cache_clear on adopt
pub struct LookupCaches {
    pub cache: ModelInfoCache,
    pub full_cache: ModelInfoCache,
    pub keys: Mutex<ModelCostKeys>,
}

impl<Client: ModelInfoClient> CatalogLookup<Client> {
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
    pub fn resolved(&self, model: &str, provider: Option<&str>) -> Option<Box<RawValue>> {
        let loaded = self.model_cost.load();
        let caches = self.caches(&loaded);
        cached(&caches.cache, model, provider)
            .or_else(|| cached(&caches.full_cache, model, provider))
            .or_else(|| self.uncached(&loaded, &caches, model, provider))
    }
    pub(crate) fn full_raw(&self, model: &str, provider: Option<&str>) -> Option<Box<RawValue>> {
        let loaded = self.model_cost.load();
        let caches = self.caches(&loaded);
        if let Some(found) = cached(&caches.full_cache, model, provider) {
            return Some(found);
        }
        let raw = self.uncached(&loaded, &caches, model, provider)?;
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

fn cached(cache: &ModelInfoCache, model: &str, provider: Option<&str>) -> Option<Box<RawValue>> {
    let handle = cache.find(model, provider, None)?;
    let info = handle.lock().unwrap_or_else(PoisonError::into_inner);
    to_raw_value(&*info).ok()
}
