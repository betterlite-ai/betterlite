use std::sync::Arc;

// The injected cache's Redis backend, returned as is; the accessor never builds a second cache.
pub trait SpendCounterRedisSource {
    type Redis;

    fn redis_cache(&self) -> Option<Arc<Self::Redis>>;
}
