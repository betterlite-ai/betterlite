use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_auth::auth_cache::{AuthCache, gateway_cache};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::disk::Clock;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::sections::auth_cache::Settings;

use super::error::LifespanError;

// betterlite-cache's MEMORY_MAX_SIZE_PER_ITEM_KIB, which is crate-private there
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;

pub struct GatewayAuthCache {
    cache: AuthCache<DualCache<LocalMemoryOps>>,
    memory_ttl: f64,
    redis_ttl: Option<f64>,
}

impl GatewayAuthCache {
    pub fn build(settings: &Settings) -> Result<Self, LifespanError> {
        let ordinary = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock())
            .map_err(|_error| LifespanError::AuthCache)?;
        let key_objects = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock())
            .map_err(|_error| LifespanError::AuthCache)?;
        let cache = gateway_cache(
            Arc::new(ordinary),
            Arc::new(key_objects),
            None,
            DualCacheSettings {
                default_in_memory_ttl: Some(settings.gateway_memory_ttl),
                default_redis_ttl: settings.gateway_redis_ttl,
                batch_cache_expiry: None,
                max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
                redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
            },
            settings.management_object_ttl,
        );
        Ok(Self {
            cache,
            memory_ttl: settings.gateway_memory_ttl,
            redis_ttl: settings.gateway_redis_ttl,
        })
    }

    #[must_use]
    pub const fn memory_ttl(&self) -> f64 {
        self.memory_ttl
    }

    #[must_use]
    pub const fn redis_ttl(&self) -> Option<f64> {
        self.redis_ttl
    }

    #[must_use]
    pub const fn auth_cache(&self) -> &AuthCache<DualCache<LocalMemoryOps>> {
        &self.cache
    }
}

fn wall_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    })
}
