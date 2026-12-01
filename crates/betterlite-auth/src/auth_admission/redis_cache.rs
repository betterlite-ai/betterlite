use std::sync::Arc;

// The injected spend counter cache, whose Redis backend the auth phase scopes its counter batch to.
// The accessor returns that backend and never builds a second cache.
pub trait SpendCounterRedisSource {
    type Redis;

    fn redis_cache(&self) -> Option<Arc<Self::Redis>>;
}
