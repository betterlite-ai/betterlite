use async_trait::async_trait;
use betterlite_auth::auth_cache::keys::CacheKey;

use super::error::CacheEvictionError;

// B734's evict_and_broadcast, injected because a task checkout has no live user_api_key_cache to reach.
#[async_trait]
pub trait EndUserCacheEviction: Send + Sync {
    async fn evict(&self, keys: &[String]) -> Result<(), CacheEvictionError>;
}

// The server's auth cache is not built in this binary yet, so there is nothing to evict; B830.yaml records it.
pub struct NoopEndUserCache;

#[async_trait]
impl EndUserCacheEviction for NoopEndUserCache {
    async fn evict(&self, _keys: &[String]) -> Result<(), CacheEvictionError> {
        Ok(())
    }
}

// _end_user_cache_keys: every requested id, then the registry that any restriction change can move ids in or out of.
#[must_use]
pub fn end_user_cache_keys(user_ids: &[String]) -> Vec<String> {
    let mut keys = user_ids
        .iter()
        .map(|user_id| CacheKey::EndUserId(user_id.as_str()).render())
        .collect::<Vec<_>>();
    keys.push(CacheKey::EndUserRestrictedRegistry.render());
    keys
}
