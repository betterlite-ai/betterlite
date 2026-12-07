use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;

use super::error::JwtMappingCacheError;

// B878's evict_and_broadcast behind a port so the write tests can record and fail the post-commit call.
#[async_trait::async_trait]
pub trait JwtMappingCache: Send + Sync {
    async fn evict(&self, cache_keys: &[String]) -> Result<(), JwtMappingCacheError>;
}

#[async_trait::async_trait]
impl JwtMappingCache for AuthInvalidation {
    async fn evict(&self, cache_keys: &[String]) -> Result<(), JwtMappingCacheError> {
        InvalidationTransport::evict_and_broadcast(self.transport.as_ref(), cache_keys, self).await;
        Ok(())
    }
}
