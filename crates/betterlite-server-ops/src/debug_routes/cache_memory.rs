use std::collections::BTreeMap;

use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_core::caching::lookup::json::cache_value_json;
use betterlite_models::decisions::Json;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CacheSnapshot {
    pub cache_dict: BTreeMap<String, Json>,
    pub ttl_dict: BTreeMap<String, f64>,
}

pub trait CacheSource: Send + Sync {
    fn snapshot(&self) -> CacheSnapshot;
}

impl CacheSource for LocalMemoryOps {
    fn snapshot(&self) -> CacheSnapshot {
        let mut snapshot = CacheSnapshot::default();
        let entries = self.ttl_entries().unwrap_or_else(|error| {
            tracing::warn!(%error, "could not enumerate the local cache");
            Vec::new()
        });
        for (key, expiry) in entries {
            match self.get_cache(&key) {
                Ok(Some(value)) => {
                    snapshot
                        .cache_dict
                        .insert(key.clone(), cache_value_json(&value));
                    snapshot.ttl_dict.insert(key, expiry);
                }
                // A read can expire a key that was present in the TTL list.
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "could not read a local cache entry"),
            }
        }
        snapshot
    }
}
