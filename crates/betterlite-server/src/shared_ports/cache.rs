pub mod params;

mod failure;
mod reinit;
mod runtime;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::configuration::cache::Cache;
use betterlite_cache::disk::Clock as CacheClock;
use betterlite_cache::dual_cache::DualCache;
use betterlite_redis::redis_cache::RedisCache;

use crate::cache_settings_update::manager::CacheSettingsManager;
use crate::coord_redis_boot::attach::{ConfigCacheTarget, UsageCacheTarget};
use crate::proxy_router::handle::RouterHandle;
use crate::redis_cache_wiring::build::RedisCacheWiring;

// litellm.cache, the global /cache/settings replaces while requests read it
#[derive(Default)]
pub struct ResponseCacheSlot {
    held: RwLock<Option<Arc<Cache>>>,
}

impl ResponseCacheSlot {
    #[must_use]
    pub fn get(&self) -> Option<Arc<Cache>> {
        self.held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    // /cache/settings swaps litellm.cache under the requests already reading it
    pub fn replace(&self, cache: Arc<Cache>) {
        *self.held.write().unwrap_or_else(PoisonError::into_inner) = Some(cache);
    }
}

// the cluster-wide config cache attach_usage_redis replaces, and whether it holds a Redis before that
pub trait ConfigCacheSlot: ConfigCacheTarget {
    fn has_redis(&self) -> bool;

    fn as_target(&self) -> &dyn ConfigCacheTarget;
}

impl<Memory: MemoryCacheOps> ConfigCacheSlot for DualCache<Memory> {
    fn has_redis(&self) -> bool {
        self.redis_cache
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn as_target(&self) -> &dyn ConfigCacheTarget {
        self
    }
}

// what B8377's attach_usage_redis takes, owned for as long as the response cache runtime lives; Send and Sync because CacheReinit is
pub struct CacheAttachTargets {
    pub spend_counter: Arc<dyn UsageCacheTarget + Send + Sync>,
    pub cli_sso: Arc<dyn UsageCacheTarget + Send + Sync>,
    pub config: Arc<dyn ConfigCacheSlot + Send + Sync>,
    pub auth: Arc<dyn UsageCacheTarget + Send + Sync>,
}

impl CacheAttachTargets {
    pub fn new(
        spend_counter: Arc<dyn UsageCacheTarget + Send + Sync>,
        cli_sso: Arc<dyn UsageCacheTarget + Send + Sync>,
        config: Arc<dyn ConfigCacheSlot + Send + Sync>,
        auth: Arc<dyn UsageCacheTarget + Send + Sync>,
    ) -> Self {
        Self {
            spend_counter,
            cli_sso,
            config,
            auth,
        }
    }
}

// every collaborator _init_cache reads besides the stored params
pub struct CacheRuntimeEnv {
    pub environment: BTreeMap<String, String>,
    pub wiring: Arc<RedisCacheWiring>,
    pub router: Arc<RouterHandle>,
    pub enable_redis_auth_cache: bool,
    pub clock: CacheClock,
}

impl CacheRuntimeEnv {
    pub fn new(
        environment: BTreeMap<String, String>,
        wiring: Arc<RedisCacheWiring>,
        router: Arc<RouterHandle>,
        enable_redis_auth_cache: bool,
        clock: CacheClock,
    ) -> Self {
        Self {
            environment,
            wiring,
            router,
            enable_redis_auth_cache,
            clock,
        }
    }
}

pub struct ResponseCacheReinit {
    pub slot: Arc<ResponseCacheSlot>,
    pub usage: Arc<Mutex<Option<Arc<RedisCache>>>>,
    pub redis_ttl: Arc<Mutex<Option<f64>>>,
    pub attach: CacheAttachTargets,
    pub env: CacheRuntimeEnv,
}

// ProxyConfig._init_cache's startup caller publishes the resolved coordination Redis; the database reload leaves it alone
pub struct CacheRuntime {
    pub slot: Arc<ResponseCacheSlot>,
    pub reinit: Arc<ResponseCacheReinit>,
    pub settings: Arc<CacheSettingsManager>,
    pub usage: Arc<Mutex<Option<Arc<RedisCache>>>>,
}
