mod tests;

use std::sync::Arc;

use betterlite_auth::auth_cache::{AuthCache, WriteOptions, WriteTtl};
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_mcp::toolset_cache::invalidate::invalidate_toolset_cache;
use betterlite_mcp::toolset_cache::{CachedToolset, ToolsetCache};
use betterlite_server_mcp::mcp_toolsets_and_sessions::ports::ToolsetCacheInvalidator;

// every toolset key starts with this, so the eviction walks the partition those keys land in
const TOOLSET_KEY_PREFIX: &str = "toolset_";

// LiteLLM's user_api_key_cache as the toolset cache: the name lookup and the union's permissions live in it, so one eviction reaches both
#[derive(Clone)]
pub struct AuthToolsetCache {
    pub cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
}

impl ToolsetCache for AuthToolsetCache {
    type Error = BackendError;

    async fn get(&self, key: &str) -> Option<CachedToolset> {
        // The auth cache's typed reader only accepts objects. CachedToolset also
        // decodes LiteLLM's bare string for a negative name lookup.
        let payload = self.cache.async_get(key, false).await?;
        match serde_json::to_value(payload).and_then(serde_json::from_value) {
            Ok(cached) => Some(cached),
            Err(error) => {
                // LiteLLM rebuilds the model from the cached dict, so an unreadable entry reads as a miss and the row is read again
                tracing::warn!(%error, key, "the cached toolset is unreadable, reading the row again");
                None
            }
        }
    }

    async fn set(&self, key: &str, value: &CachedToolset, ttl_secs: f64) {
        let options = WriteOptions {
            ttl: Some(WriteTtl { seconds: ttl_secs }),
            local_only: false,
            refresh_ttl: false,
        };
        if let Err(error) = self.cache.async_set(Some(key), value, options).await {
            tracing::warn!(%error, key, "the toolset could not be cached");
        }
    }

    // LiteLLM pops matching keys from the in-memory layer only; Redis entries run out on their ttl
    fn remove_where(&self, matches: &dyn Fn(&str) -> bool) -> Result<(), BackendError> {
        let memory = self.cache.in_memory_cache_for(TOOLSET_KEY_PREFIX);
        for (key, _expiry) in memory.ttl_entries()? {
            if matches(&key) {
                memory.delete_cache(&key)?;
            }
        }
        Ok(())
    }

    fn management_object_ttl(&self) -> f64 {
        self.cache.management_object_ttl()
    }
}

impl ToolsetCacheInvalidator for AuthToolsetCache {
    fn invalidate(&self, toolset_id: Option<&str>) {
        invalidate_toolset_cache(self, toolset_id);
    }
}
