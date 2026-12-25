use std::sync::Arc;

use betterlite_models::full_model_metadata::cache::{MetadataCaches, ModelInfoCache};
use indexmap::IndexMap;
use serde_json::value::RawValue;

use super::model_info_caches;

// The live cost entries after an in-place registration and the read caches records read from them are stored in.
pub struct LiveCostSnapshot {
    pub entries: Option<Arc<IndexMap<String, Box<RawValue>>>>,
    pub model_info_cache: ModelInfoCache,
    pub metadata_caches: MetadataCaches,
}

impl LiveCostSnapshot {
    #[must_use]
    pub fn new(entries: Option<Arc<IndexMap<String, Box<RawValue>>>>, capacity: i64) -> Self {
        Self {
            entries,
            model_info_cache: ModelInfoCache::new(capacity),
            metadata_caches: model_info_caches(capacity),
        }
    }

    // drops the records read from this snapshot so the next read resolves from its cost entries
    pub fn clear_caches(&self) {
        self.model_info_cache.cache_clear();
        self.metadata_caches.full.cache_clear();
        self.metadata_caches.helper.cache_clear();
    }
}
