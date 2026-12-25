use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_guardrails::guardrail_scan_cache::ScanCacheStore;
use betterlite_models::decisions::Json;
use std::convert::Infallible;
use std::sync::Arc;
// LiteLLM's GUARDRAIL_SCANNED_MESSAGES_CACHE_TTL_SECONDS
pub(super) const SCAN_CACHE_TTL_SECONDS: i64 = 86_400_i64;
// The Bedrock incremental scan keeps scanned text hashes in the proxy's usage cache
pub(super) struct UsageScanCache {
    pub(super) cache: Arc<DualCache<LocalMemoryOps>>,
}
impl ScanCacheStore for UsageScanCache {
    type Error = Infallible;
    async fn get(&self, key: &str) -> Result<Option<Vec<String>>, Self::Error> {
        let Some(Json::List(items)) = self.cache.async_get_cache(key, false).await else {
            return Ok(None);
        };
        let mut hashes = Vec::with_capacity(items.len());
        for item in items {
            if let Json::Text(text) = item {
                hashes.push(text);
            }
        }
        Ok(Some(hashes))
    }
    async fn set(
        &self,
        key: &str,
        hashes: Vec<String>,
        ttl_seconds: i64,
    ) -> Result<(), Self::Error> {
        let value = Json::List(hashes.into_iter().map(Json::Text).collect());
        let ttl = f64::from(i32::try_from(ttl_seconds).unwrap_or(i32::MAX));
        let options = CacheOptions {
            ttl: Some(ttl),
            local_only: false,
            refresh_ttl: false,
        };
        self.cache.async_set_cache(key, &value, options).await;
        Ok(())
    }
}
