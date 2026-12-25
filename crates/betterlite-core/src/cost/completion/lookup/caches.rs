use std::sync::{Mutex, PoisonError};

use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::lemonade_model_metadata::ModelInfoClient;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::huggingface_model_info;
use betterlite_models::model_metadata_resolution::{MetadataRequest, get_model_info_helper};
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::source::CatalogSnapshot;
use futures_util::FutureExt as _;
use serde_json::value::{RawValue, to_raw_value};

use super::CatalogLookup;
use crate::cost::call_price::model_names::{bounded_repo_path, inferred_hf};
use crate::cost::completion::resolver::MetadataCacheKind as Cache;

// the model info caches and the lowercase key map one loaded cost map fills; a swap starts a fresh set, LiteLLM's cache_clear on adopt
pub struct LookupCaches {
    pub cache: ModelInfoCache,
    pub full_cache: ModelInfoCache,
    pub keys: Mutex<ModelCostKeys>,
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

// a cache miss resolves over the loaded map, keeping its lowercase keys in that map's caches
pub(super) fn uncached<Client>(
    lookup: &CatalogLookup<Client>,
    loaded: &CatalogSnapshot,
    caches: &LookupCaches,
    model: &str,
    provider: Option<&str>,
) -> Option<Box<RawValue>>
where
    Client: ModelInfoClient,
{
    let resolution = lookup.resolution(loaded);
    if !bounded_repo_path(model) && inferred_hf(model, provider, &resolution) {
        return huggingface_model_info(model, None).ok();
    }
    let environment = lookup.environment(loaded, &resolution);
    let request = MetadataRequest {
        model,
        custom_llm_provider: provider,
        api_base: None,
        api_key: None,
    };
    let mut keys = caches.keys.lock().unwrap_or_else(PoisonError::into_inner);
    let result = get_model_info_helper(
        &request,
        &environment,
        &mut keys,
        &NoDynamicMetadata,
        &lookup.hf,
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

impl<Client: ModelInfoClient> PriceLookup for CatalogLookup<Client> {
    fn effective_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        serde_json::from_str(self.resolved(model, custom_llm_provider)?.get()).ok()
    }

    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        let loaded = self.model_cost.load();
        serde_json::from_str(loaded.cost_map.entries.get(key)?.get()).ok()
    }

    fn effective_priced_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        self.priced(Cache::Helper, model, custom_llm_provider)
    }
}
