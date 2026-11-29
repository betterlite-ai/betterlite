use std::sync::{Arc, Mutex, PoisonError};

use betterlite_redis::redis_cache::RedisCache;

use super::{
    CacheAttachTargets, CacheRuntime, CacheRuntimeEnv, ResponseCacheReinit, ResponseCacheSlot,
};
use crate::cache_settings_update::manager::{CacheParams, CacheReinitError, CacheSettingsManager};

impl CacheRuntime {
    pub fn new(
        usage_redis: Option<Arc<RedisCache>>,
        attach: CacheAttachTargets,
        env: CacheRuntimeEnv,
    ) -> Self {
        let usage = Arc::new(Mutex::new(usage_redis));
        let slot = Arc::new(ResponseCacheSlot::default());
        let reinit = Arc::new(ResponseCacheReinit {
            slot: Arc::clone(&slot),
            usage: Arc::clone(&usage),
            redis_ttl: Arc::new(Mutex::new(None)),
            attach,
            env,
        });
        Self {
            slot,
            reinit,
            settings: Arc::new(CacheSettingsManager::default()),
            usage,
        }
    }

    pub fn init_cache(
        &self,
        params: &CacheParams,
    ) -> Result<Option<Arc<RedisCache>>, CacheReinitError> {
        let resolved = self.reinit.init_cache_usage(params)?;
        self.publish_usage_redis(resolved.clone());
        Ok(resolved)
    }

    pub fn publish_usage_redis(&self, redis: Option<Arc<RedisCache>>) {
        *self.usage.lock().unwrap_or_else(PoisonError::into_inner) = redis;
    }

    #[must_use]
    pub fn usage_redis(&self) -> Option<Arc<RedisCache>> {
        self.usage
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}
