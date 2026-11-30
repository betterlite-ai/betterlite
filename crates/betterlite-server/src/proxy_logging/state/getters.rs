use std::sync::Arc;

use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_logging::hanging_requests::clock::Clock;

// LiteLLM's InternalUsageCache ping: a Redis-backed usage counter is re-read every second
const USAGE_CACHE_TTL_SECONDS: f64 = 1.0;
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;

pub(super) fn usage_cache(clock: Clock) -> Result<Arc<DualCache<LocalMemoryOps>>, BackendError> {
    let memory = Arc::new(LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, clock)?);
    Ok(Arc::new(DualCache::new(
        memory,
        None,
        DualCacheSettings {
            default_in_memory_ttl: Some(USAGE_CACHE_TTL_SECONDS),
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
    )))
}
