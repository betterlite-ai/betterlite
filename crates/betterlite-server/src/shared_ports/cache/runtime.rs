use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_prompts::redis_semantic_cache::live::CloudTarget;
use betterlite_redis::redis_cache::RedisCache;

use betterlite_server_ops::semantic_cache::{SemanticDeps, redis_settings_origin};

use super::{
    CacheAttachTargets, CacheRuntime, CacheRuntimeEnv, ConfigCacheSlot, ResponseCacheReinit,
    ResponseCacheSlot,
};
use crate::cache_settings_update::manager::{CacheParams, CacheReinitError, CacheSettingsManager};
use crate::coord_redis_boot::attach::ConfigCacheTarget;

struct CoordinationSlot {
    inner: Arc<dyn ConfigCacheSlot + Send + Sync>,
    origin: Arc<RwLock<CloudTarget>>,
    usage: Arc<Mutex<Option<Arc<RedisCache>>>>,
}

impl ConfigCacheTarget for CoordinationSlot {
    fn replace_redis(&self, redis: Arc<RedisCache>) {
        let origin = redis_settings_origin(&redis.transport.settings);
        *self.origin.write().unwrap_or_else(PoisonError::into_inner) =
            CloudTarget::Coordination(origin);
        *self.usage.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&redis));
        self.inner.replace_redis(redis);
    }
}

impl ConfigCacheSlot for CoordinationSlot {
    fn has_redis(&self) -> bool {
        self.inner.has_redis()
    }

    fn as_target(&self) -> &dyn ConfigCacheTarget {
        self
    }
}

impl CacheRuntime {
    #[must_use]
    pub fn new(
        usage_redis: Option<Arc<RedisCache>>,
        mut attach: CacheAttachTargets,
        env: CacheRuntimeEnv,
        deps: SemanticDeps,
    ) -> Self {
        if let Some(cache) = &usage_redis {
            let origin = redis_settings_origin(&cache.transport.settings);
            *deps
                .cloud_target
                .write()
                .unwrap_or_else(PoisonError::into_inner) = CloudTarget::Coordination(origin);
        }
        let usage = Arc::new(Mutex::new(usage_redis));
        let settings_config = Arc::clone(&attach.config);
        attach.config = Arc::new(CoordinationSlot {
            inner: Arc::clone(&settings_config),
            origin: Arc::clone(&deps.cloud_target),
            usage: Arc::clone(&usage),
        });
        let slot = Arc::new(ResponseCacheSlot::default());
        let reinit = Arc::new(ResponseCacheReinit {
            slot: Arc::clone(&slot),
            usage: Arc::clone(&usage),
            redis_ttl: Arc::new(Mutex::new(None)),
            deps,
            attach,
            settings_config,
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
        self.usage
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone_from(&resolved);
        Ok(resolved)
    }

    #[must_use]
    pub fn usage_redis(&self) -> Option<Arc<RedisCache>> {
        self.usage
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}
