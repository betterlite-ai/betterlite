use std::sync::{Arc, Mutex, PoisonError};

use betterlite_prompts::redis_semantic_cache::live::redis_origin;
use betterlite_redis::redis_cache::RedisCache;
use secrecy::ExposeSecret as _;
use url::Url;

use betterlite_server_ops::semantic_cache::SemanticDeps;

use super::{
    CacheAttachTargets, CacheRuntime, CacheRuntimeEnv, ResponseCacheReinit, ResponseCacheSlot,
};
use crate::cache_settings_update::manager::{CacheParams, CacheReinitError, CacheSettingsManager};

impl CacheRuntime {
    #[must_use]
    pub fn new(
        usage_redis: Option<Arc<RedisCache>>,
        attach: CacheAttachTargets,
        env: CacheRuntimeEnv,
        mut deps: SemanticDeps,
    ) -> Self {
        if let Some(cache) = &usage_redis {
            let settings = &cache.transport.settings;
            let endpoint = if let Some(url) = &settings.url {
                Url::parse(url.expose_secret()).ok()
            } else {
                let tls = settings.ssl.unwrap_or_default();
                let scheme = if tls { "rediss" } else { "redis" };
                let port = settings.port.unwrap_or(6379);
                let target = |host: &str| Url::parse(&format!("{scheme}://{host}:{port}")).ok();
                settings.host.as_deref().and_then(target)
            };
            deps.cloud_target = endpoint.as_ref().and_then(redis_origin);
        }
        let usage = Arc::new(Mutex::new(usage_redis));
        let slot = Arc::new(ResponseCacheSlot::default());
        let reinit = Arc::new(ResponseCacheReinit {
            slot: Arc::clone(&slot),
            usage: Arc::clone(&usage),
            redis_ttl: Arc::new(Mutex::new(None)),
            deps,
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
