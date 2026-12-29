use std::sync::{Arc, Mutex, PoisonError};

use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::full_model_metadata::{
    HelperQuery, HelperSources, get_model_info_helper_cached,
};
use betterlite_models::lemonade_model_metadata::ModelInfoClient;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::{
    HfConfigClient, huggingface_model_info,
};
use betterlite_models::model_metadata_resolution::{MetadataRequest, get_model_info_helper};
use betterlite_models::price_lookup::PricedModel;
use betterlite_models::source::derived::CatalogDerived;
use futures_util::FutureExt as _;
use serde_json::value::{RawValue, to_raw_value};

use super::{CatalogLookup, LoadedLookup};
use crate::cost::call_price::model_names::{bounded_repo_path, inferred_hf};
use crate::cost::completion::resolver::{MetadataCacheKind as Cache, priced_model};

pub struct LookupCaches {
    pub helper: ModelInfoCache,
    pub full: ModelInfoCache,
    pub keys: Mutex<ModelCostKeys>,
}

impl<Client> CatalogLookup<Client> {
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
    pub(super) fn cached_info(&self, model: &str, provider: Option<&str>) -> Option<Box<RawValue>> {
        cached(&self.caches.helper, model, provider)
            .or_else(|| cached(&self.caches.full, model, provider))
    }
    pub(super) fn uncached(&self, model: &str, provider: Option<&str>) -> Option<Box<RawValue>> {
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
        let mut keys = self
            .caches
            .keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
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
