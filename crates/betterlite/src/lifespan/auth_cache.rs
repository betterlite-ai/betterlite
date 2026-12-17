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

pub type AuthCacheMemory = DualCache<LocalMemoryOps>;
pub type AuthCacheInstance = AuthCache<AuthCacheMemory>;
pub type AuthCacheArc = Arc<AuthCacheInstance>;

pub struct GatewayAuthCache<C = AuthCacheArc> {
    pub cache: C,
    pub memory_ttl: f64,
    pub redis_ttl: Option<f64>,
}

fn build_cache(settings: &Settings) -> Result<AuthCacheInstance, LifespanError> {
    let ordinary = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock())
        .map_err(|_error| LifespanError::AuthCache)?;
    let key_objects = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock())
        .map_err(|_error| LifespanError::AuthCache)?;
    Ok(gateway_cache(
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
    ))
}

impl GatewayAuthCache<AuthCacheArc> {
    pub fn build_shared(settings: &Settings) -> Result<Self, LifespanError> {
        Ok(Self {
            cache: Arc::new(build_cache(settings)?),
            memory_ttl: settings.gateway_memory_ttl,
            redis_ttl: settings.gateway_redis_ttl,
        })
    }

    // the concrete cache the auth-cache and invalidation tests build directly
    pub fn build(
        settings: &Settings,
    ) -> Result<GatewayAuthCache<AuthCacheInstance>, LifespanError> {
        GatewayAuthCache::<AuthCacheInstance>::build(settings)
    }
}

impl GatewayAuthCache<AuthCacheInstance> {
    pub fn build(settings: &Settings) -> Result<Self, LifespanError> {
        Ok(Self {
            cache: build_cache(settings)?,
            memory_ttl: settings.gateway_memory_ttl,
            redis_ttl: settings.gateway_redis_ttl,
        })
    }
}

fn wall_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    })
}
