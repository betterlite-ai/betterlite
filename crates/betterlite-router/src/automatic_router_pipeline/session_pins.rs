use async_trait::async_trait;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_models::decisions::Json;

use crate::complexity_sessions::error::SessionCacheError;
use crate::complexity_sessions::ports::SessionPinCache;

// ComplexityRouter's pins live in Router.cache, whose DualCache logs a backend failure and answers a miss instead
#[async_trait]
impl<Memory: MemoryCacheOps + 'static> SessionPinCache for DualCache<Memory> {
    async fn get(&self, key: &str) -> Result<Option<Json>, SessionCacheError> {
        Ok(self.async_get_cache(key, false).await)
    }

    async fn set(&self, key: &str, value: Json, ttl_seconds: u32) -> Result<(), SessionCacheError> {
        let options = CacheOptions {
            ttl: Some(f64::from(ttl_seconds)),
            local_only: false,
            refresh_ttl: false,
        };
        self.async_set_cache(key, &value, options).await;
        Ok(())
    }
}
